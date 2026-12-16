#![cfg(all(feature = "encode", feature = "decode", feature = "zencodec"))]

use zencodec::encode::{
    ConflictPolicy, CustomCodecParams, CustomParamsError, DecodeComplexity, DynEncoderConfig,
    Effort, EffortError, EncodeDeclaration, EncodeJob, EncodeParams, EncodeParamsError,
    EncoderConfig, Fidelity, ResolutionAdjustment, ResolutionAxis, RowEncoder,
    enumerate_dyn_operating_points_with, enumerate_operating_points_with, select_dyn_encode_params,
    select_encode_params,
};
use zencodec::estimate::{ComputeEnvironment, ImageCharacteristics};
use zencodec::{CodecSet, ImageFormat};
use zenjxl::{
    JxlCustomParams, JxlEncoderConfig, LosslessConfig, LossyConfig, PixelLayout, ProgressiveMode,
};
use zenpixels::{PixelFormat, PixelView};

fn rgb(width: u32, height: u32) -> Vec<u8> {
    (0..height)
        .flat_map(|y| {
            (0..width).flat_map(move |x| {
                [
                    (x * 19 + y * 3 + x * y) as u8,
                    (x * 7 + y * 11 + (x ^ y) * 29) as u8,
                    (x * 5 + y * 13 + ((x / 8) ^ (y / 8)) * 73) as u8,
                ]
            })
        })
        .collect()
}

#[test]
fn effort_support_uses_discrete_native_presets() {
    for fidelity in [Fidelity::Lossless, Fidelity::butteraugli(1.0)] {
        let template = JxlEncoderConfig::new().with_fidelity(fidelity);
        let support = template.supported_efforts();
        let max = if fidelity != Fidelity::Lossless && cfg!(feature = "butteraugli-loop") {
            13
        } else {
            12
        };
        assert_eq!(support.native_range(), Some([1, max]));
        assert!(support.supports_adaptive());
        assert!(!support.supports_work_budget());
        let image = ImageCharacteristics::new(47, 41, PixelFormat::RGB8_SRGB);
        for step in support.steps() {
            let configured = template.clone().try_with_effort(step.effort()).unwrap();
            assert_eq!(configured.effort(), Some(step.effort()));
            assert_eq!(
                configured
                    .try_resolve_operating_point(&image)
                    .unwrap()
                    .effective_native_effort(),
                step.native_effort()
            );
        }
        let matching = EncodeParams::new()
            .with_effort(Effort::Fixed(0.0))
            .with_custom(JxlCustomParams::new().with_effort(1));
        let point = template
            .try_resolve_operating_point_with(&matching, &image)
            .unwrap();
        assert_eq!(point.effective_native_effort(), Some(1));
        for effort in [
            Effort::Fixed(f32::NAN),
            Effort::Adaptive(-1.0),
            Effort::Fixed(f32::INFINITY),
        ] {
            assert_eq!(
                template.check_effort(effort),
                Err(EffortError::InvalidValue)
            );
        }
        for effort in [
            Effort::work(10),
            Effort::CodecSpecific(max + 1),
            Effort::Fixed(2.0),
        ] {
            assert_eq!(template.check_effort(effort), Err(EffortError::Unsupported));
        }
        let params = EncodeParams::new()
            .with_effort(Effort::Fixed(2.0))
            .with_conflict_policy(ConflictPolicy::SnapToSupported);
        let point = template
            .try_resolve_operating_point_with(&params, &image)
            .unwrap();
        assert_eq!(point.effective_native_effort(), Some(max));
        assert!(matches!(
            point.adjustments(),
            [ResolutionAdjustment::Clamped {
                axis: ResolutionAxis::Effort,
                ..
            }]
        ));
    }
}

#[test]
fn conflicts_are_atomic_and_replayable() {
    let config = JxlEncoderConfig::new();
    let image = ImageCharacteristics::new(64, 64, PixelFormat::RGB8_SRGB);
    let conflicting = EncodeParams::new()
        .with_fidelity(Fidelity::butteraugli(2.0))
        .with_effort(Effort::CodecSpecific(2))
        .with_decode_complexity(DecodeComplexity::Fast)
        .with_custom(
            JxlCustomParams::new()
                .with_distance(3.0)
                .with_effort(5)
                .with_faster_decoding(4),
        );
    assert!(matches!(
        config.clone().try_with_params(&conflicting),
        Err(EncodeParamsError::Custom(CustomParamsError::Conflict {
            axis: ResolutionAxis::Fidelity,
            ..
        }))
    ));
    for (policy, distance, effort, tier) in [
        (ConflictPolicy::PreferStandard, 2.0, 2, 2),
        (ConflictPolicy::SnapToSupported, 2.0, 2, 2),
        (ConflictPolicy::PreferCustom, 3.0, 5, 4),
    ] {
        let request = conflicting.clone().with_conflict_policy(policy);
        let point = config
            .try_resolve_operating_point_with(&request, &image)
            .unwrap();
        assert_eq!(point.requested_fidelity(), Some(Fidelity::butteraugli(2.0)));
        assert_eq!(
            point.effective_fidelity(),
            Some(Fidelity::butteraugli(distance))
        );
        assert_eq!(point.effective_native_effort(), Some(effort));
        assert_eq!(point.effective_decode_level(), Some(tier));
        assert_eq!(
            point.requested_decode_complexity(),
            Some(DecodeComplexity::Fast)
        );
        assert_eq!(point.adjustments().len(), 3);
        assert!(!point.is_exact());
        let replay = point.apply_to_params(&request);
        let replayed = config
            .try_resolve_operating_point_with(&replay, &image)
            .unwrap();
        assert!(point.collapses_with(&replayed));
        assert!(replayed.is_exact());
    }
    assert_eq!(
        config
            .try_resolve_operating_point(&image)
            .unwrap()
            .effective_fidelity(),
        Some(Fidelity::butteraugli(1.0))
    );
}

#[derive(Debug)]
struct Foreign;
impl CustomCodecParams for Foreign {
    fn format(&self) -> ImageFormat {
        ImageFormat::Png
    }
    fn dyn_eq(&self, other: &dyn CustomCodecParams) -> bool {
        (other as &dyn std::any::Any).is::<Self>()
    }
}

#[test]
fn reports_foreign_payloads_alpha_and_advice() {
    let config = JxlEncoderConfig::new();
    let image = ImageCharacteristics::new(16, 16, PixelFormat::RGBA8_SRGB);
    let request = EncodeParams::new().with_custom(Foreign);
    for policy in [ConflictPolicy::Strict, ConflictPolicy::PreferCustom] {
        assert!(matches!(
            config
                .clone()
                .try_with_params(&request.clone().with_conflict_policy(policy)),
            Err(EncodeParamsError::Custom(
                CustomParamsError::ForeignType { .. }
            ))
        ));
    }
    for policy in [
        ConflictPolicy::PreferStandard,
        ConflictPolicy::SnapToSupported,
    ] {
        let point = config
            .try_resolve_operating_point_with(&request.clone().with_conflict_policy(policy), &image)
            .unwrap();
        assert!(matches!(
            point.adjustments(),
            [ResolutionAdjustment::IgnoredForeignCustom { .. }]
        ));
    }
    let alpha = EncodeParams::new()
        .with_fidelity(Fidelity::Lossless)
        .with_alpha_quality(40.0);
    assert!(matches!(
        config.clone().try_with_params(&alpha),
        Err(EncodeParamsError::UnsupportedKnob {
            axis: ResolutionAxis::AlphaQuality,
            ..
        })
    ));
    assert!(matches!(
        config
            .clone()
            .try_with_params(&alpha.clone().with_alpha_quality(f32::NAN)),
        Err(EncodeParamsError::InvalidValue {
            axis: ResolutionAxis::AlphaQuality,
            ..
        })
    ));
    let ignored = alpha
        .with_conflict_policy(ConflictPolicy::SnapToSupported)
        .with_prefer_streaming(true);
    let point = config
        .try_resolve_operating_point_with(&ignored, &image)
        .unwrap();
    assert_eq!(
        point
            .adjustments()
            .iter()
            .map(ResolutionAdjustment::axis)
            .collect::<Vec<_>>(),
        [
            Some(ResolutionAxis::AlphaQuality),
            Some(ResolutionAxis::Streaming)
        ]
    );
}

#[test]
fn enumeration_selection_and_registry_agree_with_concrete_rows() {
    let config = JxlEncoderConfig::new();
    let erased: &dyn DynEncoderConfig = &config;
    let format = PixelFormat::RGB8_SRGB;
    let (width, height) = (65, 43);
    let image = ImageCharacteristics::new(width, height, format.clone());
    let declaration = EncodeDeclaration::new(width, height, format.clone());
    let base = EncodeParams::new()
        .with_fidelity(Fidelity::Lossless)
        .with_effort(Effort::Adaptive(0.1));
    let compute = ComputeEnvironment::default();
    let concrete =
        enumerate_operating_points_with(&config, &base, &image, &compute, None, Some(&declaration))
            .unwrap();
    let dynamic = enumerate_dyn_operating_points_with(
        erased,
        &base,
        &image,
        &compute,
        None,
        Some(&declaration),
    )
    .unwrap();
    assert_eq!(concrete.len(), 4);
    for (a, b) in concrete.iter().zip(&dynamic) {
        assert_eq!(a.operating_point(), b.operating_point());
        assert_eq!(a.estimate(), b.estimate());
        let plan = a.plan().unwrap().unwrap();
        assert_eq!(plan, b.plan().unwrap().unwrap());
        assert!(plan.retention.retains_full_frame());
    }
    let preferences = [
        base.clone().with_effort(Effort::work(1)),
        base.with_decode_complexity(DecodeComplexity::Fast),
    ];
    let selected = select_encode_params(
        &config,
        &preferences,
        &image,
        &compute,
        None,
        Some(&declaration),
    )
    .unwrap();
    let dyn_selected = select_dyn_encode_params(
        erased,
        &preferences,
        &image,
        &compute,
        None,
        Some(&declaration),
    )
    .unwrap();
    assert_eq!(selected.index(), 1);
    assert_eq!(selected.index(), dyn_selected.index());
    assert_eq!(selected.operating_point(), dyn_selected.operating_point());
    assert_eq!(selected.prior_rejections().len(), 1);
    for rejections in [selected.prior_rejections(), dyn_selected.prior_rejections()] {
        assert_eq!(rejections[0].index, 0);
        assert!(matches!(
            rejections[0].encode_params_error(),
            Some(EncodeParamsError::Effort(EffortError::Unsupported))
        ));
    }
    let pixels = rgb(width, height);
    let view = PixelView::new(&pixels, width, height, width as usize * 3, &format).unwrap();
    let specified = selected.operating_point().apply_to_params(&preferences[1]);
    let expected = selected.config().clone().encode(view.clone()).unwrap();
    let codecs = CodecSet::new().with_encoder(config.clone());
    for output in [
        erased
            .dyn_job_with(&specified)
            .unwrap()
            .encode(view.clone())
            .unwrap(),
        codecs
            .encode_with_params(ImageFormat::Jxl, &specified, view.clone())
            .unwrap(),
        codecs
            .encode_job_from(dyn_selected.configured().unwrap(), Some(&specified))
            .unwrap()
            .encode(view.clone())
            .unwrap(),
    ] {
        assert_eq!(output.data(), expected.data());
    }
    let mut rows = selected
        .config()
        .clone()
        .job()
        .row_encoder(&declaration)
        .unwrap();
    rows.push_rows(view.sub_rows(0, 17).unwrap()).unwrap();
    rows.push_rows(view.sub_rows(17, height - 17).unwrap())
        .unwrap();
    assert_eq!(rows.finish().unwrap().data(), expected.data());
    let decoded = zenjxl::decode(expected.data(), None, &[]).unwrap();
    assert_eq!(
        decoded.pixels.as_contiguous_bytes(),
        Some(pixels.as_slice())
    );
}

#[test]
fn native_tiers_and_flags_control_real_bitstreams() {
    let (width, height) = (129, 115);
    let pixels = rgb(width, height);
    let format = PixelFormat::RGB8_SRGB;
    let view = PixelView::new(&pixels, width, height, width as usize * 3, &format).unwrap();
    let image = ImageCharacteristics::new(width, height, format.clone());
    let config = JxlEncoderConfig::new();
    for fidelity in [Fidelity::Lossless, Fidelity::butteraugli(1.5)] {
        let base = EncodeParams::new()
            .with_fidelity(fidelity)
            .with_effort(Effort::CodecSpecific(5));
        let options = config
            .clone()
            .try_with_params(&base)
            .unwrap()
            .supported_decode_complexities();
        let mut stream = Vec::new();
        let mut fingerprints = Vec::new();
        for option in options.iter() {
            let level = option.native_level().unwrap() as u8;
            let params = base.clone().with_decode_complexity(option.tier());
            let point = config
                .try_resolve_operating_point_with(&params, &image)
                .unwrap();
            assert_eq!(point.effective_decode_level(), Some(i32::from(level)));
            assert!(point.is_exact());
            let encoded = params
                .apply(config.clone())
                .unwrap()
                .encode(view.clone())
                .unwrap();
            let expected = if fidelity == Fidelity::Lossless {
                LosslessConfig::new()
                    .with_effort(5)
                    .with_faster_decoding(level)
                    .encode(&pixels, width, height, PixelLayout::Rgb8)
                    .unwrap()
            } else {
                LossyConfig::new(1.5)
                    .with_effort(5)
                    .with_faster_decoding(level)
                    .encode(&pixels, width, height, PixelLayout::Rgb8)
                    .unwrap()
            };
            assert_eq!(encoded.data(), expected);
            let decoded = zenjxl::decode(encoded.data(), None, &[]).unwrap();
            assert_eq!(
                (decoded.pixels.width(), decoded.pixels.height()),
                (width, height)
            );
            if fidelity == Fidelity::Lossless {
                assert_eq!(
                    decoded.pixels.as_contiguous_bytes(),
                    Some(pixels.as_slice())
                );
            }
            let fingerprint = point.resolved_fingerprint().unwrap();
            assert!(!fingerprints.contains(&fingerprint));
            fingerprints.push(fingerprint);
            stream.push(encoded.into_vec());
        }
        assert_ne!(stream[0], stream[3]);
    }

    let custom = JxlCustomParams::new()
        .with_effort(5)
        .with_faster_decoding(3)
        .with_distance(2.0)
        .with_progressive(ProgressiveMode::QuantizedAcFullAc)
        .with_epf_level(0)
        .with_gaborish(false);
    let request = EncodeParams::new().with_custom(custom);
    let point = config
        .try_resolve_operating_point_with(&request, &image)
        .unwrap();
    let output = request
        .apply(config.clone())
        .unwrap()
        .encode(view.clone())
        .unwrap();
    let expected = LossyConfig::new(2.0)
        .with_effort(5)
        .with_faster_decoding(3)
        .with_progressive(ProgressiveMode::QuantizedAcFullAc)
        .with_epf_level(0)
        .with_gaborish(false)
        .encode(&pixels, width, height, PixelLayout::Rgb8)
        .unwrap();
    assert_eq!(output.data(), expected);
    assert_eq!(
        config
            .dyn_job_with(&point.apply_to_params(&request))
            .unwrap()
            .encode(view)
            .unwrap()
            .data(),
        expected
    );
}

#[test]
fn equivalent_effective_configs_share_fingerprints() {
    let config = JxlEncoderConfig::new();
    let small = ImageCharacteristics::new(32, 32, PixelFormat::RGB8_SRGB);
    let large = ImageCharacteristics::new(512, 384, PixelFormat::RGB8_SRGB);
    let base = EncodeParams::new().with_fidelity(Fidelity::Lossless);
    let adaptive = base.clone().with_effort(Effort::Adaptive(0.1));
    let at = |params: &EncodeParams, image: &ImageCharacteristics| {
        config
            .try_resolve_operating_point_with(params, image)
            .unwrap()
    };
    let small_point = at(&adaptive, &small);
    assert_eq!(small_point.effective_native_effort(), Some(10));
    assert!(small_point.collapses_with(&at(
        &base.clone().with_effort(Effort::CodecSpecific(10)),
        &small
    )));
    assert_ne!(
        at(&adaptive, &large).resolved_fingerprint(),
        small_point.resolved_fingerprint()
    );
    assert_ne!(
        at(&adaptive, &small.clone().with_frame_count(100)).resolved_fingerprint(),
        small_point.resolved_fingerprint()
    );
    let a = at(
        &EncodeParams::new().with_fidelity(Fidelity::codec_quality(10.0)),
        &small,
    );
    let b = at(
        &EncodeParams::new().with_fidelity(Fidelity::codec_quality(20.0)),
        &small,
    );
    assert!(a.collapses_with(&b));
    let gain_map = config.clone().with_gain_map(vec![1]);
    assert_ne!(
        gain_map
            .try_resolve_operating_point(&small)
            .unwrap()
            .resolved_fingerprint(),
        config
            .try_resolve_operating_point(&small)
            .unwrap()
            .resolved_fingerprint()
    );
}

#[test]
fn vardct_alpha_quality_changes_only_the_alpha_request() {
    let (width, height) = (33, 31);
    let mut pixels = Vec::new();
    for (i, color) in rgb(width, height).as_chunks::<3>().0.iter().enumerate() {
        pixels.extend_from_slice(color);
        pixels.push((i * 73 % 256) as u8);
    }
    let format = PixelFormat::RGBA8_SRGB;
    let view = PixelView::new(&pixels, width, height, width as usize * 4, &format).unwrap();
    let image = ImageCharacteristics::new(width, height, format.clone());
    let config = JxlEncoderConfig::new();
    let request = EncodeParams::new().with_effort(Effort::CodecSpecific(3));
    let exact = request.clone().with_alpha_quality(100.0);
    let quantized = request.with_alpha_quality(15.0);
    let exact_point = config
        .try_resolve_operating_point_with(&exact, &image)
        .unwrap();
    let point = config
        .try_resolve_operating_point_with(&quantized, &image)
        .unwrap();
    assert!(point.is_exact());
    assert_ne!(
        point.resolved_fingerprint(),
        exact_point.resolved_fingerprint()
    );
    let exact = config
        .clone()
        .try_with_params(&exact)
        .unwrap()
        .encode(view.clone())
        .unwrap();
    let lossy = config
        .dyn_job_with(&point.apply_to_params(&quantized))
        .unwrap()
        .encode(view)
        .unwrap();
    let decoded = |data| zenjxl::decode(data, None, &[]).unwrap().pixels;
    let original_alpha: Vec<_> = pixels.iter().skip(3).step_by(4).copied().collect();
    let alpha = |data| {
        decoded(data)
            .as_contiguous_bytes()
            .unwrap()
            .iter()
            .skip(3)
            .step_by(4)
            .copied()
            .collect::<Vec<_>>()
    };
    assert_eq!(alpha(exact.data()), original_alpha);
    assert_ne!(alpha(lossy.data()), original_alpha);
}

#[test]
fn size_and_decoder_cost_use_the_active_mode_and_content_class() {
    use zencodec::estimate::ContentClass;
    let config = JxlEncoderConfig::new();
    let request = EncodeParams::new()
        .with_fidelity(Fidelity::Lossless)
        .with_effort(Effort::CodecSpecific(7))
        .with_decode_complexity(DecodeComplexity::Fastest);
    let image = ImageCharacteristics::new(1024, 1024, PixelFormat::RGB8_SRGB);
    let photo = config
        .try_resolve_operating_point_with(
            &request,
            &image.clone().with_content_class(ContentClass::Photo),
        )
        .unwrap();
    let graphic = config
        .try_resolve_operating_point_with(
            &request,
            &image.with_content_class(ContentClass::Graphic),
        )
        .unwrap();
    assert!(graphic.relative_file_size().unwrap() > photo.relative_file_size().unwrap());
    assert!(graphic.decode_cost().unwrap() > photo.decode_cost().unwrap());
    assert!(photo.collapses_with(&graphic));
}

#[test]
fn adaptive_animation_matches_the_resolved_native_effort() {
    use zencodec::animation::FrameDuration;
    use zencodec::encode::AnimationFrameEncoder;

    let width = 160;
    let height = 120;
    let frame_count = 7;
    let pixels = rgb(width, height);
    let format = PixelFormat::RGB8_SRGB;
    let image =
        ImageCharacteristics::new(width, height, format.clone()).with_frame_count(frame_count);
    let view = PixelView::new(&pixels, width, height, width as usize * 3, &format).unwrap();
    let config = JxlEncoderConfig::new().with_fidelity(Fidelity::Lossless);
    let adaptive = config
        .clone()
        .try_with_effort(Effort::Adaptive(0.1))
        .unwrap();
    let point = adaptive.try_resolve_operating_point(&image).unwrap();
    let fixed = config
        .try_with_effort(point.effective_effort().unwrap())
        .unwrap();
    let encode = |config: JxlEncoderConfig| {
        let mut frames = config.job().animation_frame_encoder().unwrap();
        frames
            .begin(width, height, format.clone(), Some(frame_count))
            .unwrap();
        for _ in 0..frame_count {
            frames
                .push_frame_exact(view.clone(), FrameDuration::from_millis(40), None)
                .unwrap();
        }
        frames.finish(None).unwrap().into_vec()
    };
    assert_eq!(encode(adaptive), encode(fixed));
}

#[cfg(feature = "butteraugli-loop")]
#[test]
fn switching_to_lossless_keeps_the_existing_native_effort_clamp() {
    let config = JxlEncoderConfig::new()
        .try_with_effort(Effort::CodecSpecific(13))
        .unwrap()
        .with_fidelity(Fidelity::Lossless);
    let image = ImageCharacteristics::new(32, 32, PixelFormat::RGB8_SRGB);
    let point = config.try_resolve_operating_point(&image).unwrap();
    assert_eq!(point.requested_effort(), Some(Effort::CodecSpecific(13)));
    assert_eq!(point.effective_effort(), Some(Effort::CodecSpecific(12)));
}
