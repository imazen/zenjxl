//! Checked requests and the native settings used by all encode entry points.

use super::{JxlEncMode, JxlEncoderConfig};
use crate::resolved_state::{float_bits, gaborish};
use alloc::{borrow::Cow, vec::Vec};
use jxl_encoder::codec::resolve_effort;
use jxl_encoder::{EncodeMode, ProgressiveMode, calibrated_jxl_quality, quality_to_distance};
use zencodec::ImageFormat;
use zencodec::encode::{
    ConflictPolicy, ConflictResolution, CustomCodecParams, CustomParamsError, DecodeComplexity,
    DecodeComplexityError, DecodeComplexityOption, Effort, EffortError, EffortSupport,
    EncodeParams, EncodeParamsError, EncoderConfig, Fidelity, FidelityTargetError, LossyTarget,
    OperatingPoint, ResolutionAdjustment, ResolutionAxis, custom_params_eq,
};
use zencodec::estimate::ImageCharacteristics;

const PRACTICAL: [i32; 2] = [1, 10];
const ARCHIVAL: f32 = 1.5;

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

pub(super) fn encode_mode(lossless: bool) -> EncodeMode {
    if lossless {
        EncodeMode::Lossless
    } else {
        EncodeMode::Lossy
    }
}

fn max_effort(lossless: bool) -> i32 {
    i32::from(
        resolve_effort(encode_mode(lossless), Effort::ARCHIVAL, 1)
            .expect("archival effort is supported in both JXL modes"),
    )
}

fn to_level(native: i32, lossless: bool) -> f32 {
    if native > 10 {
        1.0 + (ARCHIVAL - 1.0) * Effort::normalize_from_range(native, [10, max_effort(lossless)])
    } else {
        Effort::normalize_from_range(native, PRACTICAL)
    }
}

pub(super) fn native_for_pixels(effort: Effort, pixels: u64, lossless: bool) -> Option<u8> {
    let effort = if let Effort::CodecSpecific(native) = effort {
        // A fidelity change can carry a native effort from the other mode.
        Effort::CodecSpecific(native.clamp(1, max_effort(lossless)))
    } else {
        effort
    };
    resolve_effort(encode_mode(lossless), effort, pixels).ok()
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

impl JxlEncoderConfig {
    pub(super) fn effort_support(&self) -> EffortSupport {
        self.mode.native_codec_config().supported_efforts()
    }

    pub(super) fn check_native_effort(&self, effort: Effort) -> Result<(), EffortError> {
        resolve_effort(encode_mode(self.lossless), effort, 1).map(|_| ())
    }

    pub(super) fn decode_options(&self) -> Cow<'static, [DecodeComplexityOption]> {
        self.mode
            .native_codec_config()
            .supported_decode_complexities()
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
                Some(request @ Effort::Fixed(_))
                    if native_for_pixels(request, 1, self.lossless).map(i32::from)
                        == Some(native) =>
                {
                    false
                }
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

    pub(super) fn operating_point(
        &self,
        image: &ImageCharacteristics,
    ) -> Result<OperatingPoint, EncodeParamsError> {
        let pixels = image
            .pixels()
            .saturating_mul(u64::from(image.frame_count()));
        let mode = self.mode.for_pixels(self.effort_request, pixels);
        let native = mode.native_codec_config();
        let evidence = native.try_resolve_operating_point(image)?;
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
                if let Some(enabled) = gaborish(config) {
                    custom = custom.with_gaborish(enabled);
                }
                Fidelity::butteraugli(config.distance())
            }
        };
        let effort = i32::from(mode.native_effort());
        let fingerprint = match self.gain_map() {
            Some(gain) => native.resolved_fingerprint(image, Some(&gain.jhgm_payload)),
            None => evidence
                .resolved_fingerprint()
                .expect("native operating points have a settings fingerprint"),
        };
        let mut point = OperatingPoint::new(decode_tier(self.faster_decoding))
            .with_resolved_fingerprint(fingerprint)
            .with_effective_fidelity(fidelity)
            .with_effective_effort(Effort::CodecSpecific(effort))
            .with_effective_native_effort(effort)
            .with_effective_decode_level(i32::from(self.faster_decoding))
            .with_resolved_custom(custom.with_effort(effort));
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
        if let Some(cost) = evidence.decode_cost() {
            point = point.with_decode_cost(cost);
        }
        if let Some(size) = evidence.relative_file_size()
            && self.lossy_config().is_none_or(|config| {
                self.gaborish.is_none_or(|enabled| {
                    enabled
                        == jxl_encoder::LossyConfig::new(config.distance())
                            .with_effort(config.effort())
                            .gaborish()
                })
            })
        {
            point = point.with_relative_file_size(size);
        }
        Ok(point)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolved_state::ResolvedState;
    use core::hash::Hasher;
    use zenpixels::{AlphaMode, ChannelOrder, Primaries, SampleType, Transfer};

    #[test]
    fn native_fingerprint_matches_legacy_colored_gain_map() {
        let gain_map = [2, 4, 6, 8];
        let format = super::super::rgb_format(
            SampleType::U8,
            ChannelOrder::Rgb,
            Primaries::DisplayP3,
            Transfer::Srgb,
            AlphaMode::None,
        );
        let image = ImageCharacteristics::new(96, 80, format.clone());
        let template = JxlEncoderConfig::new().with_gain_map(gain_map.to_vec());
        let color = format.color();
        let expected = ResolvedState::VarDct(template.lossy_config().unwrap(), false)
            .fingerprint(Some(color), Some(&gain_map))
            .finish();
        let point = template.try_resolve_operating_point(&image).unwrap();
        assert_eq!(point.requested_fidelity(), None);
        assert_eq!(point.resolved_fingerprint(), Some(expected));
    }
}
