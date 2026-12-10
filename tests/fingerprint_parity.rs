#![cfg(all(feature = "encode", feature = "zencodec", feature = "__expert"))]

use zencodec::encode::{DecodeComplexity, Effort, EncodeParams, EncoderConfig, Fidelity};
use zencodec::estimate::ImageCharacteristics;
use zenjxl::sweep::{
    AlphaCoding, SweepVariant, fingerprint, resolve_distance_for_quality, variant_from_cell_id,
};
use zenjxl::{JxlCustomParams, JxlEncoderConfig, ProgressiveMode, quality_to_distance};
use zenpixels::{ColorSpace, PixelFormat, Primaries};

#[test]
fn sweep_and_operating_point_share_the_native_fingerprint() {
    let encoder = JxlEncoderConfig::new();
    let lossy = variant_from_cell_id("vd-e7_zen_def_d1").unwrap();
    let lossless = variant_from_cell_id("mod-e7_def").unwrap();
    let efforts = [
        (Effort::Fixed(0.0), 1, 32, 32),
        (Effort::CodecSpecific(7), 7, 32, 32),
        (Effort::Adaptive(0.1), 10, 32, 32),
        (Effort::Adaptive(0.1), 5, 512, 384),
    ];
    let tiers = [
        (0, Some(DecodeComplexity::Unconstrained)),
        (1, Some(DecodeComplexity::Normal)),
        (2, Some(DecodeComplexity::Fast)),
        (3, None),
        (4, Some(DecodeComplexity::Fastest)),
    ];
    let fidelities = [
        (
            Fidelity::codec_quality(10.0),
            Some(resolve_distance_for_quality(10.0)),
        ),
        (
            Fidelity::codec_quality(20.0),
            Some(resolve_distance_for_quality(20.0)),
        ),
        (
            Fidelity::codec_quality(85.0),
            Some(resolve_distance_for_quality(85.0)),
        ),
        (Fidelity::butteraugli(1.5), Some(1.5)),
        (Fidelity::Lossless, None),
    ];
    for (effort, native_effort, width, height) in efforts {
        let image = ImageCharacteristics::new(width, height, PixelFormat::RGBA8_SRGB);
        for (native_tier, complexity) in tiers {
            for (fidelity, distance) in fidelities {
                for custom in [false, true] {
                    let mut patch = JxlCustomParams::new();
                    let mut params = EncodeParams::new()
                        .with_effort(effort)
                        .with_fidelity(fidelity);
                    if let Some(complexity) = complexity {
                        params = params.with_decode_complexity(complexity);
                    } else {
                        patch = patch.with_faster_decoding(native_tier);
                    }

                    let variant = if let Some(distance) = distance {
                        let SweepVariant::Lossy(mut variant) = lossy.clone() else {
                            unreachable!()
                        };
                        variant.effort = native_effort;
                        variant.faster_decoding = native_tier;
                        variant.distance = distance;
                        if custom {
                            patch = patch
                                .with_distance(distance)
                                .with_gaborish(false)
                                .with_noise(true)
                                .with_epf_level(0)
                                .with_progressive(ProgressiveMode::QuantizedAcFullAc);
                            params = params.with_alpha_quality(70.0);
                            variant.gaborish = Some(false);
                            variant.noise = true;
                            variant.epf_level = 0;
                            variant.progressive = ProgressiveMode::QuantizedAcFullAc;
                            variant.alpha = AlphaCoding::Quantized(quality_to_distance(70.0));
                        }
                        SweepVariant::Lossy(variant)
                    } else {
                        let SweepVariant::Lossless(mut variant) = lossless.clone() else {
                            unreachable!()
                        };
                        variant.effort = native_effort;
                        variant.faster_decoding = native_tier;
                        if custom {
                            patch = patch.with_lossless(true).with_faster_decoding(native_tier);
                        }
                        SweepVariant::Lossless(variant)
                    };
                    let point = encoder
                        .try_resolve_operating_point_with(&params.with_custom(patch), &image)
                        .unwrap();
                    assert_eq!(
                        point.effective_native_effort(),
                        Some(i32::from(native_effort))
                    );
                    assert_eq!(
                        point.resolved_fingerprint(),
                        Some(fingerprint(&variant)),
                        "{effort:?} {native_tier} {fidelity:?} custom={custom}"
                    );
                }
            }
        }
    }
}

#[test]
fn configured_input_color_and_gain_map_contribute_to_the_key() {
    use zenpixels::{AlphaMode, RenderingIntent, SampleLayout};
    use zenpixels_convert::icc_profiles::{DISPLAY_P3_V2, DISPLAY_P3_V4};

    let config = JxlEncoderConfig::new();
    let variant = variant_from_cell_id("vd-e7_zen_def_d1").unwrap();
    let digest = |format| {
        config
            .try_resolve_operating_point(&ImageCharacteristics::new(32, 32, format))
            .unwrap()
            .resolved_fingerprint()
            .unwrap()
    };
    let srgb = PixelFormat::RGB8_SRGB;
    let native = digest(srgb.clone());
    assert_eq!(native, fingerprint(&variant));
    assert_eq!(native, digest(PixelFormat::RGBF32_LINEAR));
    assert_ne!(
        native,
        digest(srgb.clone().with_primaries(Primaries::DisplayP3).unwrap())
    );

    let tagged = |profile: &[u8]| {
        PixelFormat::new(
            SampleLayout::RGB8,
            ColorSpace::Icc {
                profile: profile.into(),
                color_channels: 3,
                alpha: AlphaMode::None,
                intent: RenderingIntent::RelativeColorimetric,
            },
        )
        .unwrap()
    };
    assert_ne!(native, digest(tagged(DISPLAY_P3_V2)));
    assert_ne!(digest(tagged(DISPLAY_P3_V2)), digest(tagged(DISPLAY_P3_V4)));
    assert_ne!(
        Some(native),
        config
            .clone()
            .with_gain_map(vec![1, 2, 3])
            .try_resolve_operating_point(&ImageCharacteristics::new(32, 32, srgb))
            .unwrap()
            .resolved_fingerprint()
    );
}
