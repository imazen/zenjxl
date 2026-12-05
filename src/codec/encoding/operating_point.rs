//! Checked requests and the native settings used by all encode entry points.

use super::{JxlEncMode, JxlEncoderConfig};
use alloc::{borrow::Cow, vec::Vec};
use core::hash::{Hash, Hasher};
use jxl_encoder::{ProgressiveMode, calibrated_jxl_quality, quality_to_distance};
use zencodec::ImageFormat;
use zencodec::encode::{
    ConflictPolicy, ConflictResolution, CustomCodecParams, CustomParamsError, DecodeComplexity,
    DecodeComplexityError, DecodeComplexityOption, Effort, EffortError, EffortStep, EffortSupport,
    EncodeParams, EncodeParamsError, EncoderConfig, Fidelity, FidelityTargetError, LossyTarget,
    OperatingPoint, ResolutionAdjustment, ResolutionAxis, custom_params_eq,
};
use zencodec::estimate::{ContentClass, ImageCharacteristics};

const PRACTICAL: [i32; 2] = [1, 10];
const ARCHIVAL: f32 = 1.5;
const LOSSLESS_MAX: i32 = 12;
const LOSSY_MAX: i32 = if cfg!(feature = "butteraugli-loop") {
    13
} else {
    12
};

/// Native JPEG XL overrides for [`EncodeParams`].
///
/// Each field is optional. An omitted field inherits the encoder template or
/// the corresponding standard request. Modular mode is lossless. VarDCT-only
/// controls include distance, noise, progressive passes, EPF and gaborish.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct JxlCustomParams {
    lossless: Option<bool>,
    distance_bits: Option<u32>,
    effort: Option<i32>,
    faster_decoding: Option<u8>,
    noise: Option<bool>,
    progressive: Option<ProgressiveMode>,
    epf_level: Option<i8>,
    gaborish: Option<bool>,
}

impl JxlCustomParams {
    /// Create an empty patch.
    pub fn new() -> Self {
        Self::default()
    }

    /// Pin the coding mode. `true` selects lossless Modular.
    #[must_use]
    pub fn with_lossless(mut self, lossless: bool) -> Self {
        self.lossless = Some(lossless);
        self
    }

    /// Pin the VarDCT Butteraugli distance, bypassing quality calibration.
    #[must_use]
    pub fn with_distance(mut self, distance: f32) -> Self {
        self.distance_bits = Some(float_bits(distance));
        self
    }

    /// Pin the native encoder effort.
    #[must_use]
    pub fn with_effort(mut self, effort: i32) -> Self {
        self.effort = Some(effort);
        self
    }

    /// Pin a native faster-decoding tier in `0..=4`.
    #[must_use]
    pub fn with_faster_decoding(mut self, tier: u8) -> Self {
        self.faster_decoding = Some(tier);
        self
    }

    /// Set content-estimated noise synthesis for VarDCT.
    #[must_use]
    pub fn with_noise(mut self, enabled: bool) -> Self {
        self.noise = Some(enabled);
        self
    }

    /// Set the VarDCT progressive pass schedule.
    #[must_use]
    pub fn with_progressive(mut self, mode: ProgressiveMode) -> Self {
        self.progressive = Some(mode);
        self
    }

    /// Set VarDCT edge-preserving filter iterations. `-1` selects automatic EPF.
    #[must_use]
    pub fn with_epf_level(mut self, iterations: i8) -> Self {
        self.epf_level = Some(iterations);
        self
    }

    /// Override the VarDCT gaborish prefilter.
    #[must_use]
    pub fn with_gaborish(mut self, enabled: bool) -> Self {
        self.gaborish = Some(enabled);
        self
    }

    /// Requested coding mode, when pinned.
    pub const fn lossless(&self) -> Option<bool> {
        self.lossless
    }

    /// Requested native Butteraugli distance.
    pub fn distance(&self) -> Option<f32> {
        self.distance_bits.map(f32::from_bits)
    }

    /// Requested native effort.
    pub const fn effort(&self) -> Option<i32> {
        self.effort
    }

    /// Requested native faster-decoding tier.
    pub const fn faster_decoding(&self) -> Option<u8> {
        self.faster_decoding
    }

    /// Requested noise-synthesis override.
    pub const fn noise(&self) -> Option<bool> {
        self.noise
    }

    /// Requested progressive pass schedule.
    pub const fn progressive(&self) -> Option<ProgressiveMode> {
        self.progressive
    }

    /// Requested edge-preserving filter iterations.
    pub const fn epf_level(&self) -> Option<i8> {
        self.epf_level
    }

    /// Requested gaborish override.
    pub const fn gaborish(&self) -> Option<bool> {
        self.gaborish
    }

    fn lossy_field(&self) -> Option<&'static str> {
        [
            (self.distance_bits.is_some(), "distance"),
            (self.noise == Some(true), "noise"),
            (
                self.progressive
                    .is_some_and(|p| p != ProgressiveMode::Single),
                "progressive",
            ),
            (self.epf_level.is_some_and(|n| n >= 0), "epf_level"),
            (self.gaborish == Some(true), "gaborish"),
        ]
        .into_iter()
        .find_map(|(active, field)| active.then_some(field))
    }
}

impl CustomCodecParams for JxlCustomParams {
    fn format(&self) -> ImageFormat {
        ImageFormat::Jxl
    }

    fn dyn_eq(&self, other: &dyn CustomCodecParams) -> bool {
        custom_params_eq(self, other)
    }
}

fn float_bits(value: f32) -> u32 {
    if value == 0.0 { 0 } else { value.to_bits() }
}

fn max_effort(lossless: bool) -> i32 {
    if lossless { LOSSLESS_MAX } else { LOSSY_MAX }
}

fn from_level(level: f32, lossless: bool) -> i32 {
    if level > 1.0 {
        Effort::map_level_to_range((level - 1.0) / (ARCHIVAL - 1.0), [10, max_effort(lossless)])
    } else {
        Effort::map_level_to_range(level, PRACTICAL)
    }
}

fn to_level(native: i32, lossless: bool) -> f32 {
    if native > 10 {
        1.0 + (ARCHIVAL - 1.0) * Effort::normalize_from_range(native, [10, max_effort(lossless)])
    } else {
        Effort::normalize_from_range(native, PRACTICAL)
    }
}

pub(super) fn native_for_pixels(effort: Effort, pixels: u64, lossless: bool) -> Option<u8> {
    match effort {
        Effort::Fixed(level) => Some(from_level(level, lossless) as u8),
        Effort::Adaptive(base) => Some(from_level(
            // The shared curve caps adaptive results at practical effort.
            Effort::adaptive_level_for_pixels(base, pixels),
            lossless,
        ) as u8),
        Effort::CodecSpecific(native) => Some(native.clamp(1, max_effort(lossless)) as u8),
        _ => None,
    }
}

pub(super) fn native_decode_level(tier: DecodeComplexity) -> Result<u8, DecodeComplexityError> {
    match tier {
        DecodeComplexity::Unconstrained => Ok(0),
        DecodeComplexity::Normal => Ok(1),
        DecodeComplexity::Fast => Ok(2),
        DecodeComplexity::Fastest => Ok(4),
        _ => Err(DecodeComplexityError::Unsupported),
    }
}

pub(super) fn decode_tier(native: u8) -> DecodeComplexity {
    match native {
        4 => DecodeComplexity::Fastest,
        2 | 3 => DecodeComplexity::Fast,
        1 => DecodeComplexity::Normal,
        _ => DecodeComplexity::Unconstrained,
    }
}

fn effort_step(native: i32, lossless: bool, label: &'static str) -> EffortStep {
    EffortStep::new(Effort::Fixed(to_level(native, lossless)), label)
        .with_native_effort(native)
        .with_archival(native > 10)
}

impl JxlEncoderConfig {
    pub(super) fn effort_support(&self) -> EffortSupport {
        let max = max_effort(self.lossless);
        let mut steps = Vec::from([
            effort_step(1, self.lossless, "Fastest"),
            effort_step(3, self.lossless, "Fast"),
            effort_step(6, self.lossless, "Balanced"),
            effort_step(7, self.lossless, "Encoder default"),
            effort_step(8, self.lossless, "High"),
            effort_step(10, self.lossless, "Maximum practical"),
            effort_step(11, self.lossless, "Extended search"),
        ]);
        if max == 13 {
            steps.push(effort_step(12, self.lossless, "Multi-seed search"));
        }
        steps.push(effort_step(max, self.lossless, "Archival"));
        EffortSupport::new(steps)
            .with_max_fixed(Some(ARCHIVAL))
            .with_native_range([1, max])
            .with_adaptive(true)
    }

    pub(super) fn check_native_effort(&self, effort: Effort) -> Result<(), EffortError> {
        effort.validate()?;
        match effort {
            Effort::Fixed(level) if level <= ARCHIVAL => Ok(()),
            Effort::Adaptive(base) if base <= 1.0 => Ok(()),
            Effort::CodecSpecific(effort) if (1..=max_effort(self.lossless)).contains(&effort) => {
                Ok(())
            }
            _ => Err(EffortError::Unsupported),
        }
    }

    pub(super) fn decode_options(&self) -> Cow<'static, [DecodeComplexityOption]> {
        if self.lossless {
            Cow::Borrowed(&MODULAR_DECODE)
        } else {
            Cow::Borrowed(&VARDCT_DECODE)
        }
    }

    pub(super) fn apply_params(
        mut self,
        params: &EncodeParams,
        adjustments: &mut Vec<ResolutionAdjustment>,
    ) -> Result<Self, EncodeParamsError> {
        use ResolutionAxis::{
            AlphaQuality, Custom, DecodeComplexity as Decode, Effort as Work, Fidelity as Quality,
        };
        let policy = params.conflict_policy();
        let (custom, foreign) = policy.extract_custom::<JxlCustomParams>(params)?;
        adjustments.extend(foreign);
        let mut custom = custom.cloned().unwrap_or_default();
        let mut fidelity = params.fidelity();
        let mut effort = params.effort();
        let mut decode = params.decode_complexity();
        let mut alpha = params.alpha_quality();

        if let Some(value) = custom.distance()
            && (!value.is_finite() || !(0.0..=25.0).contains(&value))
        {
            return Err(invalid(Custom, "JXL distance must be finite and in 0..=25"));
        }
        if let Some(level) = custom.faster_decoding
            && level > 4
        {
            return Err(invalid(Custom, "JXL faster_decoding must be in 0..=4"));
        }
        if let Some(level) = custom.epf_level
            && !(-1..=3).contains(&level)
        {
            return Err(invalid(Custom, "JXL EPF level must be in -1..=3"));
        }
        if let Some(q) = alpha
            && (!q.is_finite() || !(0.0..=100.0).contains(&q))
        {
            return Err(invalid(
                AlphaQuality,
                "alpha_quality must be finite and in 0..=100",
            ));
        }

        if let Some(Fidelity::Lossy(LossyTarget::CodecSpecificQuality(quality))) = fidelity
            && quality.is_finite()
            && !(0.0..=100.0).contains(&quality)
        {
            if policy != ConflictPolicy::SnapToSupported {
                return Err(invalid(Quality, "JXL quality must be in 0..=100"));
            }
            fidelity = Some(Fidelity::codec_quality(quality.clamp(0.0, 100.0)));
            adjustments.push(ResolutionAdjustment::Clamped {
                axis: Quality,
                detail: "JXL quality clamped to 0..=100",
            });
        }
        if let Some(request) = fidelity {
            // Validate the standard request even when it conflicts with a native pin.
            match self.check_fidelity_target(request) {
                Ok(()) => {}
                Err(FidelityTargetError::Substituted { resolved })
                    if policy == ConflictPolicy::SnapToSupported
                        && matches!(
                            request,
                            Fidelity::Lossy(LossyTarget::ApproxButteraugli(_))
                        ) =>
                {
                    fidelity = Some(resolved);
                    adjustments.push(ResolutionAdjustment::Clamped {
                        axis: Quality,
                        detail: "JXL distance clamped to 0..=25",
                    });
                }
                Err(err) => return Err(err.into()),
            }
        }

        if custom.lossless == Some(true) && custom.lossy_field().is_some() {
            return Err(CustomParamsError::Conflict {
                axis: Quality,
                detail: "lossless Modular cannot use VarDCT overrides",
            }
            .into());
        }
        if let Some(request) = fidelity {
            let lossless = request == Fidelity::Lossless;
            if custom.lossless.is_some_and(|mode| mode != lossless) {
                if use_custom(
                    policy,
                    Quality,
                    "lossless",
                    "JXL coding mode conflicts with fidelity",
                    adjustments,
                )? {
                    fidelity = None;
                } else {
                    custom.lossless = None;
                }
            }
            if fidelity.is_some() && lossless {
                if let Some(field) = custom.lossy_field() {
                    if use_custom(
                        policy,
                        Quality,
                        field,
                        "lossless fidelity disables VarDCT controls",
                        adjustments,
                    )? {
                        fidelity = None;
                        custom.lossless = Some(false);
                    } else {
                        let JxlCustomParams {
                            lossless,
                            effort,
                            faster_decoding,
                            ..
                        } = custom;
                        custom = JxlCustomParams {
                            lossless,
                            effort,
                            faster_decoding,
                            ..JxlCustomParams::new()
                        };
                    }
                }
            } else if fidelity.is_some()
                && let Some(distance) = custom.distance()
                && Some(distance) != fidelity.and_then(distance_for_fidelity)
            {
                if use_custom(
                    policy,
                    Quality,
                    "distance",
                    "JXL distance conflicts with fidelity",
                    adjustments,
                )? {
                    fidelity = None;
                } else {
                    custom.distance_bits = None;
                }
            }
        }
        if let Some(request) = fidelity {
            self = self.try_with_fidelity(request)?;
        }
        if let Some(lossless) = custom.lossless {
            self = self.set_lossless(lossless);
        }
        if let Some(distance) = custom.distance() {
            self = self.set_lossless(false).with_distance(distance);
        }
        if self.lossless
            && let Some(field) = custom.lossy_field()
        {
            if use_custom(
                policy,
                Quality,
                field,
                "lossless template disables VarDCT controls",
                adjustments,
            )? {
                self = self.set_lossless(false);
            } else {
                custom.noise = None;
                custom.progressive = None;
                custom.epf_level = None;
                custom.gaborish = None;
            }
        }

        if alpha.is_some() && self.lossless {
            if policy == ConflictPolicy::Strict {
                return Err(EncodeParamsError::UnsupportedKnob {
                    axis: AlphaQuality,
                    detail: "independent alpha quality requires VarDCT",
                });
            }
            alpha = None;
            adjustments.push(ResolutionAdjustment::IgnoredUnsupported {
                axis: AlphaQuality,
                detail: "independent alpha quality requires VarDCT",
            });
        }
        if let Some(quality) = alpha {
            self = self.with_alpha_quality(quality);
        }

        if let Some(legacy) = params.generic_effort() {
            if effort.is_some() {
                if policy == ConflictPolicy::Strict {
                    return Err(CustomParamsError::Conflict {
                        axis: Work,
                        detail: "both generic_effort and algebraic effort were supplied",
                    }
                    .into());
                }
                adjustments.push(ResolutionAdjustment::StandardOverridden {
                    axis: Work,
                    detail: "algebraic effort took precedence over generic_effort",
                });
            } else {
                let native = legacy.clamp(1, 10);
                effort = Some(Effort::CodecSpecific(native));
                if native != legacy {
                    adjustments.push(ResolutionAdjustment::Clamped {
                        axis: Work,
                        detail: "legacy JXL effort clamped to 1..=10",
                    });
                }
            }
        }
        if let Some(request) = effort
            && let Err(err) = self.check_native_effort(request)
        {
            if err != EffortError::Unsupported || policy != ConflictPolicy::SnapToSupported {
                return Err(err.into());
            }
            effort = Some(match request {
                Effort::Fixed(_) => Effort::ARCHIVAL,
                Effort::Adaptive(_) => Effort::Adaptive(1.0),
                Effort::CodecSpecific(n) => {
                    Effort::CodecSpecific(n.clamp(1, max_effort(self.lossless)))
                }
                _ => return Err(err.into()),
            });
            adjustments.push(ResolutionAdjustment::Clamped {
                axis: Work,
                detail: "JXL effort clamped to the supported range",
            });
        }
        if let Some(native) = custom.effort {
            self.check_native_effort(Effort::CodecSpecific(native))?;
            let keep_native = match effort {
                None => true,
                Some(Effort::CodecSpecific(n)) if n == native => false,
                Some(Effort::Fixed(level)) if from_level(level, self.lossless) == native => false,
                Some(_) => use_custom(
                    policy,
                    Work,
                    "effort",
                    "JXL native effort conflicts with effort",
                    adjustments,
                )?,
            };
            if keep_native {
                effort = Some(Effort::CodecSpecific(native));
            }
        }
        if let Some(request) = effort {
            self = self.try_with_effort(request)?;
        }

        let mut native_decode = decode
            .map(native_decode_level)
            .transpose()?
            .unwrap_or(self.faster_decoding);
        if let Some(native) = custom.faster_decoding
            && (decode.is_none()
                || decode == Some(decode_tier(native))
                || use_custom(
                    policy,
                    Decode,
                    "faster_decoding",
                    "JXL native tier conflicts with decode complexity",
                    adjustments,
                )?)
        {
            native_decode = native;
            decode = Some(decode_tier(native));
        }
        if custom.gaborish == Some(true) && native_decode == 4 && !self.lossless {
            if use_custom(
                policy,
                Decode,
                "gaborish",
                "JXL tier 4 disables gaborish",
                adjustments,
            )? {
                native_decode = 3;
            } else {
                custom.gaborish = None;
            }
        }
        self.faster_decoding = native_decode;
        self.decode_request = decode.or(self.decode_request);
        if !self.lossless {
            self.noise = custom.noise.unwrap_or(self.noise);
            self.progress = custom.progressive.unwrap_or(self.progress);
            self.epf_level = custom.epf_level.unwrap_or(self.epf_level);
            self.gaborish = custom.gaborish.or(self.gaborish);
        }
        if params.prefer_streaming().is_some() {
            adjustments.push(ResolutionAdjustment::IgnoredUnsupported {
                axis: ResolutionAxis::Streaming,
                detail: "JXL still-image row encoding buffers the frame",
            });
        }
        self.rebuild_mode();
        Ok(self)
    }

    pub(super) fn operating_point(&self, image: &ImageCharacteristics) -> OperatingPoint {
        let pixels = image
            .pixels()
            .saturating_mul(u64::from(image.frame_count()));
        let mode = self.mode.for_pixels(self.effort_request, pixels);
        let tier = decode_tier(self.faster_decoding);
        let mut custom = JxlCustomParams::new()
            .with_lossless(self.lossless)
            .with_faster_decoding(self.faster_decoding);
        let fidelity = match mode.as_ref() {
            JxlEncMode::Lossless(_) => Fidelity::Lossless,
            JxlEncMode::Lossy(config) => {
                custom = custom
                    .with_distance(config.distance())
                    .with_noise(config.noise())
                    .with_progressive(config.progressive())
                    .with_epf_level(config.epf_level());
                // VarDCT disables the filter at low distance and at tier 4.
                if config.distance() > 0.5 && self.faster_decoding < 4 {
                    custom = custom.with_gaborish(config.gaborish());
                }
                Fidelity::butteraugli(config.distance())
            }
        };
        let effort = i32::from(mode.native_effort());
        custom = custom.with_effort(effort);
        let mut hash = Fingerprint(0xcbf29ce484222325);
        (
            custom.lossless,
            custom.distance_bits,
            custom.effort,
            custom.faster_decoding,
            custom.noise,
            custom.progressive.map(|p| p as u8),
            custom.epf_level,
            custom.gaborish,
            self.lossy_config()
                .and_then(|c| c.alpha_distance())
                .map(float_bits),
            self.gain_map().map(|gm| gm.jhgm_payload.as_slice()),
        )
            .hash(&mut hash);
        let mut point = OperatingPoint::new(tier)
            .with_resolved_fingerprint(hash.finish())
            .with_effective_fidelity(fidelity)
            .with_effective_effort(Effort::CodecSpecific(effort))
            .with_effective_native_effort(effort)
            .with_effective_decode_level(i32::from(self.faster_decoding))
            .with_resolved_custom(custom);
        if let Some(fidelity) = self.resolved_target_fidelity() {
            point = point.with_requested_fidelity(fidelity);
        }
        if let Some(request) = self.effort_request {
            point = point.with_requested_effort(request);
            if matches!(request, Effort::Fixed(level) if level != to_level(effort, self.lossless)) {
                point = point.with_adjustment(ResolutionAdjustment::Snapped {
                    axis: ResolutionAxis::Effort,
                    detail: "JXL fixed effort snapped to a discrete native preset",
                });
            }
        }
        if let Some(request) = self.decode_request {
            point = point.with_requested_decode_complexity(request);
        }
        let graphic = matches!(
            image.content_class(),
            Some(ContentClass::Graphic | ContentClass::Text)
        );
        let level = usize::from(self.faster_decoding);
        let (decode_cost, size) = match (self.lossless, graphic) {
            (true, true) => (MODULAR_GRAPHIC_COST[level], MODULAR_GRAPHIC_SIZE[level]),
            (true, false) => (MODULAR_PHOTO_COST[level], MODULAR_PHOTO_SIZE[level]),
            (false, true) => (VARDCT_GRAPHIC_COST[level], VARDCT_GRAPHIC_SIZE[level]),
            (false, false) => (VARDCT_PHOTO_COST[level], VARDCT_PHOTO_SIZE[level]),
        };
        point = point.with_decode_cost(decode_cost);

        // The size ratios hold effort and fidelity fixed. Report them only
        // in the measured region, where decode tools are the variable.
        let baseline_tools = self.lossy_config().is_none_or(|c| {
            c.distance() == 1.0
                && !c.noise()
                && c.progressive() == ProgressiveMode::Single
                && c.epf_level() == -1
                && self.gaborish.is_none_or(|enabled| {
                    enabled
                        == jxl_encoder::LossyConfig::new(c.distance())
                            .with_effort(c.effort())
                            .gaborish()
                })
                && c.alpha_distance().is_none()
        });
        if effort == 7
            && baseline_tools
            && *image.pixel_format() == zenpixels::PixelFormat::RGB8_SRGB
        {
            point = point.with_relative_file_size(size);
        }
        point
    }
}

fn invalid(axis: ResolutionAxis, detail: &'static str) -> EncodeParamsError {
    EncodeParamsError::InvalidValue { axis, detail }
}

fn use_custom(
    policy: ConflictPolicy,
    axis: ResolutionAxis,
    field: &'static str,
    detail: &'static str,
    adjustments: &mut Vec<ResolutionAdjustment>,
) -> Result<bool, CustomParamsError> {
    let (winner, adjustment) = policy.resolve_conflict(axis, field, detail)?;
    adjustments.push(adjustment);
    Ok(winner == ConflictResolution::UseCustom)
}

fn distance_for_fidelity(fidelity: Fidelity) -> Option<f32> {
    match fidelity {
        Fidelity::Lossy(LossyTarget::ApproxButteraugli(distance)) => Some(distance),
        Fidelity::Lossy(LossyTarget::CodecSpecificQuality(quality)) => {
            Some(quality_to_distance(calibrated_jxl_quality(quality)))
        }
        _ => None,
    }
}

struct Fingerprint(u64);

impl Hasher for Fingerprint {
    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(0x100000001b3);
        }
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

// Rounded medians for native tiers 0 through 4. Three CLIC photographs and
// three GB82 screenshots, RGB8 at 1024², effort 7, VarDCT distance 1.0.
// CPU ratios use single-threaded libjxl 0.13 / libjpeg-turbo 3.2.1 baseline
// 4:2:0 JPEG at quality 85, including RGB8 output. Size is relative to tier 0.
const VARDCT_PHOTO_COST: [f32; 5] = [4.5, 4.3, 3.8, 3.8, 3.5];
const VARDCT_GRAPHIC_COST: [f32; 5] = [5.8, 5.4, 4.2, 4.3, 3.6];
const MODULAR_PHOTO_COST: [f32; 5] = [40.0, 21.0, 22.0, 6.6, 5.3];
const MODULAR_GRAPHIC_COST: [f32; 5] = [44.0, 27.0, 26.0, 8.6, 6.7];
const VARDCT_PHOTO_SIZE: [f32; 5] = [1.0, 1.016, 1.013, 1.014, 1.024];
const VARDCT_GRAPHIC_SIZE: [f32; 5] = [1.0, 0.994, 1.216, 1.216, 0.917];
const MODULAR_PHOTO_SIZE: [f32; 5] = [1.0, 1.051, 1.057, 1.175, 1.148];
const MODULAR_GRAPHIC_SIZE: [f32; 5] = [1.0, 1.366, 1.388, 1.887, 1.973];

const VARDCT_DECODE: [DecodeComplexityOption; 4] = [
    DecodeComplexityOption::new(DecodeComplexity::Fastest, "Smaller transforms; no gaborish")
        .with_native_level(4)
        .with_decode_cost(VARDCT_PHOTO_COST[4]),
    DecodeComplexityOption::new(
        DecodeComplexity::Fast,
        "Smaller groups and transform search",
    )
    .with_native_level(2)
    .with_decode_cost(VARDCT_PHOTO_COST[2]),
    DecodeComplexityOption::new(DecodeComplexity::Normal, "Simpler entropy contexts")
        .with_native_level(1)
        .with_decode_cost(VARDCT_PHOTO_COST[1]),
    DecodeComplexityOption::new(DecodeComplexity::Unconstrained, "Default VarDCT")
        .with_native_level(0)
        .with_decode_cost(VARDCT_PHOTO_COST[0]),
];

const MODULAR_DECODE: [DecodeComplexityOption; 4] = [
    DecodeComplexityOption::new(DecodeComplexity::Fastest, "Static gradient trees; no LZ77")
        .with_native_level(4)
        .with_decode_cost(MODULAR_PHOTO_COST[4]),
    DecodeComplexityOption::new(DecodeComplexity::Fast, "Small groups and simpler trees")
        .with_native_level(2)
        .with_decode_cost(MODULAR_PHOTO_COST[2]),
    DecodeComplexityOption::new(DecodeComplexity::Normal, "No weighted predictor")
        .with_native_level(1)
        .with_decode_cost(MODULAR_PHOTO_COST[1]),
    DecodeComplexityOption::new(DecodeComplexity::Unconstrained, "Default Modular")
        .with_native_level(0)
        .with_decode_cost(MODULAR_PHOTO_COST[0]),
];
