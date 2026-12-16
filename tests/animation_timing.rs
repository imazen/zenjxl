//! Timing admission and encoded frame durations through the shared adapter.
#![cfg(all(feature = "encode", feature = "decode", feature = "zencodec"))]

use std::borrow::Cow;
use zencodec::animation::FrameDuration;
use zencodec::decode::{AnimationFrameDecoder as _, DecodeJob as _, DecoderConfig as _};
use zencodec::encode::{AnimationFrameEncoder as _, EncodeJob as _, EncoderConfig as _, Fidelity};
use zenjxl::{JxlDecoderConfig, JxlEncoderConfig};

#[test]
fn ordinary_rounding_preserves_total_and_rejection_preserves_phase() {
    let mut encoder = JxlEncoderConfig::new()
        .with_fidelity(Fidelity::Lossless)
        .job()
        .animation_frame_encoder()
        .unwrap();
    let pixels = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
        vec![rgb::Rgb::new(20, 40, 60); 16 * 16],
        16,
        16,
        zenpixels::PixelFormat::RGB8_SRGB,
    )
    .unwrap();
    let duration = FrameDuration::new(1, 30).unwrap();
    assert!(
        encoder
            .push_frame(
                pixels.as_view(),
                FrameDuration::new(u64::MAX, 1).unwrap(),
                None
            )
            .is_err()
    );
    let mut expected = Vec::new();
    for _ in 0..30 {
        expected.push(
            encoder
                .push_frame(pixels.as_view(), duration, None)
                .unwrap(),
        );
    }
    assert_eq!(expected[0], FrameDuration::from_millis(33));
    assert_eq!(expected[1], FrameDuration::from_millis(34));
    assert_eq!(
        expected
            .iter()
            .map(|d| d.ticks_at(1000).unwrap())
            .sum::<u64>(),
        1000
    );
    encoder
        .push_frame_exact(pixels.as_view(), FrameDuration::from_millis(10), None)
        .unwrap();
    expected.push(FrameDuration::from_millis(10));
    let bytes = encoder.finish(None).unwrap().into_vec();
    let mut decoder = JxlDecoderConfig::new()
        .job()
        .animation_frame_decoder(Cow::Owned(bytes), &[])
        .unwrap();
    for duration in expected {
        let frame = decoder.render_next_frame_owned(None).unwrap().unwrap();
        assert_eq!(frame.duration(), duration);
    }
    assert!(decoder.render_next_frame_owned(None).unwrap().is_none());
}

#[test]
fn decoder_keeps_native_fractional_clock() {
    let pixels = vec![80u8; 16 * 16 * 3];
    let frames = [
        jxl_encoder::AnimationFrame::new(&pixels, 1),
        jxl_encoder::AnimationFrame::new(&pixels, 2),
    ];
    let animation = jxl_encoder::AnimationParams {
        tps_numerator: 30000,
        tps_denominator: 1001,
        ..Default::default()
    };
    let bytes = jxl_encoder::LosslessConfig::default()
        .encode_animation(16, 16, jxl_encoder::PixelLayout::Rgb8, &animation, &frames)
        .unwrap();
    let mut decoder = JxlDecoderConfig::new()
        .job()
        .animation_frame_decoder(Cow::Owned(bytes), &[])
        .unwrap();
    assert_eq!(
        decoder
            .render_next_frame_owned(None)
            .unwrap()
            .unwrap()
            .duration(),
        FrameDuration::new(1001, 30000).unwrap()
    );
    assert_eq!(
        decoder
            .render_next_frame_owned(None)
            .unwrap()
            .unwrap()
            .duration(),
        FrameDuration::new(2002, 30000).unwrap()
    );
}

#[test]
fn exact_encoding_rescales_buffered_frames() {
    let mut encoder = JxlEncoderConfig::new()
        .with_fidelity(Fidelity::Lossless)
        .job()
        .animation_frame_encoder()
        .unwrap();
    let pixels = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
        vec![rgb::Rgb::new(20, 40, 60); 256],
        16,
        16,
        zenpixels::PixelFormat::RGB8_SRGB,
    )
    .unwrap();
    let durations = [
        FrameDuration::from_millis(17),
        FrameDuration::new(1001, 30000).unwrap(),
        FrameDuration::new(1, 24).unwrap(),
    ];
    for duration in durations {
        encoder
            .push_frame_exact(pixels.as_view(), duration, None)
            .unwrap();
    }
    assert!(
        encoder
            .push_frame_exact(
                pixels.as_view(),
                FrameDuration::new(1, u32::MAX).unwrap(),
                None
            )
            .is_err()
    );
    let mut decoder = JxlDecoderConfig::new()
        .job()
        .animation_frame_decoder(Cow::Owned(encoder.finish(None).unwrap().into_vec()), &[])
        .unwrap();
    for duration in durations {
        assert_eq!(
            decoder
                .render_next_frame_owned(None)
                .unwrap()
                .unwrap()
                .duration(),
            duration
        );
    }
    assert!(decoder.render_next_frame_owned(None).unwrap().is_none());
}

#[test]
fn truncated_animation_never_succeeds_with_a_shortened_sequence() {
    let pixels = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
        vec![rgb::Rgb::new(100, 50, 200); 16 * 16],
        16,
        16,
        zenpixels::PixelFormat::RGB8_SRGB,
    )
    .unwrap();
    let mut encoder = JxlEncoderConfig::new()
        .with_fidelity(Fidelity::Lossless)
        .job()
        .animation_frame_encoder()
        .unwrap();
    for ms in [10u32, 20, 30] {
        encoder
            .push_frame(pixels.as_view(), FrameDuration::from_millis(ms), None)
            .unwrap();
    }
    let encoded = encoder.finish(None).unwrap();
    let mut incomplete_successes = Vec::new();
    for end in 1..encoded.data().len() {
        let Ok(mut decoder) = JxlDecoderConfig::new()
            .job()
            .animation_frame_decoder(Cow::Borrowed(&encoded.data()[..end]), &[])
        else {
            continue;
        };
        let mut frames = 0;
        loop {
            match decoder.render_next_frame(None) {
                Ok(Some(_)) => frames += 1,
                Ok(None) => {
                    if frames != 3 {
                        incomplete_successes.push((end, frames));
                    }
                    break;
                }
                Err(_) => break,
            }
        }
    }
    assert!(
        incomplete_successes.is_empty(),
        "truncation accepted partial animation: {incomplete_successes:?}"
    );
}

#[test]
fn decoder_preserves_native_tick_products_above_u32() {
    let pixels = vec![100u8; 16 * 16 * 3];
    let clock = jxl_encoder::AnimationParams {
        tps_numerator: 1,
        tps_denominator: 1024,
        num_loops: 1,
        ..jxl_encoder::AnimationParams::default()
    };
    let frames = [jxl_encoder::AnimationFrame::new(&pixels, u32::MAX)];
    let bytes = jxl_encoder::LosslessConfig::new()
        .with_effort(1)
        .encode_animation(16, 16, jxl_encoder::PixelLayout::Rgb8, &clock, &frames)
        .unwrap();
    let mut decoder = JxlDecoderConfig::new()
        .job()
        .with_limits(zencodec::ResourceLimits::none())
        .animation_frame_decoder(Cow::Owned(bytes), &[])
        .unwrap();
    let frame = decoder.render_next_frame(None).unwrap().unwrap();
    let expected = u64::from(u32::MAX) * 1024;
    assert!(expected > u64::from(u32::MAX));
    assert_eq!(frame.duration(), FrameDuration::new(expected, 1).unwrap());
    assert!(decoder.render_next_frame(None).unwrap().is_none());
}

#[test]
fn rational_clock_rescales_earlier_frames_and_preserves_source_pixels() {
    let pixels = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
        vec![rgb::Rgb::new(100, 50, 200); 16 * 16],
        16,
        16,
        zenpixels::PixelFormat::RGB8_SRGB,
    )
    .unwrap();
    for durations in [
        vec![(1001u64, 30_000u32), (1001, 15_000), (1, 60)],
        vec![(3, 1), (6, 1), (9, 1)],
        vec![(u64::from(u32::MAX) * 1024, 1)],
        vec![(u64::from(u32::MAX), 1), (u64::from(u32::MAX), 1)],
    ] {
        let mut encoder = JxlEncoderConfig::new()
            .with_fidelity(Fidelity::Lossless)
            .job()
            .with_loop_count(Some(2))
            .animation_frame_encoder()
            .unwrap();
        for &(n, d) in &durations {
            encoder
                .push_frame_exact(pixels.as_view(), FrameDuration::new(n, d).unwrap(), None)
                .unwrap();
        }
        let encoded = encoder.finish(None).unwrap();
        let mut decoder = JxlDecoderConfig::new()
            .job()
            .with_limits(zencodec::ResourceLimits::none())
            .animation_frame_decoder(Cow::Borrowed(encoded.data()), &[])
            .unwrap();
        assert_eq!(decoder.loop_count(), Some(2));
        for (index, (n, d)) in durations.into_iter().enumerate() {
            let frame = decoder.render_next_frame(None).unwrap().unwrap();
            assert_eq!(frame.duration(), FrameDuration::new(n, d).unwrap());
            assert_eq!(frame.frame_index(), index as u32);
            for row in 0..16 {
                assert_eq!(frame.pixels().row(row), pixels.as_view().row(row));
            }
        }
        assert!(decoder.render_next_frame(None).unwrap().is_none());
    }
}

#[test]
fn clock_overflow_and_helper_zero_reject_without_rescaling_accepted_frame() {
    let pixels = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
        vec![rgb::Rgb::new(100, 50, 200); 16 * 16],
        16,
        16,
        zenpixels::PixelFormat::RGB8_SRGB,
    )
    .unwrap();
    let mut encoder = JxlEncoderConfig::new()
        .with_fidelity(Fidelity::Lossless)
        .job()
        .animation_frame_encoder()
        .unwrap();
    assert!(
        encoder
            .push_frame_exact(pixels.as_view(), FrameDuration::from_millis(0), None)
            .is_err()
    );
    let duration = FrameDuration::new(1, 1 << 30).unwrap();
    encoder
        .push_frame_exact(pixels.as_view(), duration, None)
        .unwrap();
    assert!(
        encoder
            .push_frame_exact(
                pixels.as_view(),
                FrameDuration::new(1, (1 << 30) - 1).unwrap(),
                None,
            )
            .is_err()
    );
    encoder
        .push_frame_exact(pixels.as_view(), duration, None)
        .unwrap();
    let encoded = encoder.finish(None).unwrap();
    let mut decoder = JxlDecoderConfig::new()
        .with_level10_animation(core::num::NonZeroU64::new(8).unwrap())
        .job()
        .animation_frame_decoder(Cow::Borrowed(encoded.data()), &[])
        .unwrap();
    for _ in 0..2 {
        assert_eq!(
            decoder.render_next_frame(None).unwrap().unwrap().duration(),
            duration
        );
    }
    assert!(decoder.render_next_frame(None).unwrap().is_none());
}

#[test]
fn cumulative_admission_limits_and_unknown_color_are_atomic() {
    use zencodec::ResourceLimits;
    use zencodec::errors::{ErrorCategory, LimitKind, ResourceError};

    let input = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
        vec![rgb::Rgb::new(100, 50, 200); 16 * 16],
        16,
        16,
        zenpixels::PixelFormat::RGB8_SRGB,
    )
    .unwrap();
    for (limits, expected_kind) in [
        (
            ResourceLimits::none().with_max_animation_ms(1),
            LimitKind::Duration,
        ),
        (
            ResourceLimits::none().with_max_total_pixels(16 * 16 * 3),
            LimitKind::TotalPixels,
        ),
    ] {
        let mut encoder = JxlEncoderConfig::new()
            .with_fidelity(Fidelity::Lossless)
            .job()
            .with_limits(limits)
            .animation_frame_encoder()
            .unwrap();
        let duration = FrameDuration::new(1, 3000).unwrap();
        for _ in 0..3 {
            encoder
                .push_frame_exact(input.as_view(), duration, None)
                .unwrap();
        }
        let err = encoder
            .push_frame_exact(input.as_view(), duration, None)
            .unwrap_err();
        assert_eq!(
            err.error().category(),
            ErrorCategory::Resource(ResourceError::Limits(expected_kind))
        );
        let bytes = encoder.finish(None).unwrap();
        let mut decoder = JxlDecoderConfig::new()
            .with_level10_animation(core::num::NonZeroU64::new(8).unwrap())
            .job()
            .animation_frame_decoder(Cow::Borrowed(bytes.data()), &[])
            .unwrap();
        for _ in 0..3 {
            assert_eq!(
                decoder.render_next_frame(None).unwrap().unwrap().duration(),
                duration
            );
        }
        assert!(decoder.render_next_frame(None).unwrap().is_none());
    }

    // max_output_bytes enforcement on animation finish.
    let mut output_capped = JxlEncoderConfig::new()
        .with_fidelity(Fidelity::Lossless)
        .job()
        .with_limits(ResourceLimits::none().with_max_output(16))
        .animation_frame_encoder()
        .unwrap();
    output_capped
        .push_frame_exact(input.as_view(), FrameDuration::from_millis(10), None)
        .unwrap();
    let err = output_capped.finish(None).unwrap_err();
    assert_eq!(
        err.error().category(),
        ErrorCategory::Resource(ResourceError::Limits(LimitKind::OutputSize))
    );

    // Unknown transfer rejects atomically without poisoning the encoder.
    let mut encoder = JxlEncoderConfig::new()
        .with_fidelity(Fidelity::Lossless)
        .job()
        .animation_frame_encoder()
        .unwrap();
    let unknown_fmt = zenpixels::PixelFormat::RGB8_SRGB
        .with_transfer(zenpixels::Transfer::Unknown)
        .unwrap();
    let unknown = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
        vec![rgb::Rgb::new(100, 50, 200); 16 * 16],
        16,
        16,
        unknown_fmt,
    )
    .unwrap();
    assert!(
        encoder
            .push_frame_exact(unknown.as_view(), FrameDuration::from_millis(10), None)
            .is_err()
    );
    encoder
        .push_frame_exact(input.as_view(), FrameDuration::from_millis(10), None)
        .unwrap();
    assert!(encoder.finish(None).is_ok());
}

#[test]
fn hdr_animation_color_context_and_samples_survive_reencoding() {
    use core::num::NonZeroU64;
    use zenpixels::{
        AlphaMode, Cicp, ColorSpace, HlgMode, PixelBuf, PixelFormat, Primaries, SampleLayout,
        SignalRange, Transfer,
    };

    for (primaries, transfer, expected_cicp) in [
        (Primaries::Bt709, Transfer::Linear, Cicp::new(1, 8, 0, true)),
        (Primaries::Bt2020, Transfer::Pq, Cicp::new(9, 16, 0, true)),
        (
            Primaries::Bt2020,
            Transfer::Hlg(HlgMode::Scene),
            Cicp::new(9, 18, 0, true),
        ),
    ] {
        let color = ColorSpace::rgb(
            primaries,
            transfer,
            SignalRange::Full,
            AlphaMode::Straight,
            None,
        );
        let format = PixelFormat::new(SampleLayout::RGBA16, color).unwrap();
        let pixels_u16: Vec<rgb::Rgba<u16>> = (0..17 * 13)
            .map(|i| {
                let base = i * 4;
                rgb::Rgba::new(
                    (base * 173 + 32769) as u16,
                    ((base + 1) * 173 + 32769) as u16,
                    ((base + 2) * 173 + 32769) as u16,
                    ((base + 3) * 173 + 32769) as u16,
                )
            })
            .collect();
        let mut frames: Vec<PixelBuf> = (0..3)
            .map(|_| {
                PixelBuf::from_typed::<rgb::Rgba<u16>>(pixels_u16.clone(), 17, 13, format.clone())
                    .unwrap()
                    .with_origin(zenpixels::ColorOrigin::from_cicp(expected_cicp))
            })
            .collect();
        for _generation in 0..2 {
            let mut encoder = JxlEncoderConfig::new()
                .with_fidelity(Fidelity::Lossless)
                .job()
                .animation_frame_encoder()
                .unwrap();
            for input in &frames {
                encoder
                    .push_frame_exact(input.as_view(), FrameDuration::from_millis(10), None)
                    .unwrap();
            }
            let encoded = encoder.finish(None).unwrap();
            let mut decoder = JxlDecoderConfig::new()
                .with_level10_animation(NonZeroU64::new(8).unwrap())
                .job()
                .animation_frame_decoder(
                    Cow::Borrowed(encoded.data()),
                    core::slice::from_ref(&format),
                )
                .unwrap();
            let mut decoded = Vec::new();
            for expected in &frames {
                let frame = decoder.render_next_frame_owned(None).unwrap().unwrap();
                let got = frame.pixels();
                assert_eq!(got.format().color().transfer(), Some(transfer));
                assert_eq!(got.origin().unwrap().cicp(), Some(expected_cicp));
                for y in 0..13 {
                    assert_eq!(got.row(y), expected.as_view().row(y));
                }
                decoded.push(frame.into_buffer());
            }
            assert!(decoder.render_next_frame(None).unwrap().is_none());
            frames = decoded;
        }
    }
}

struct PollLimit(std::sync::atomic::AtomicUsize);
impl enough::Stop for PollLimit {
    fn check(&self) -> Result<(), enough::StopReason> {
        if self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 8 {
            Err(enough::StopReason::Cancelled)
        } else {
            Ok(())
        }
    }
}

#[test]
fn borrowed_finish_stop_reaches_native_animation_work() {
    use zencodec::how_far::StopOnly;

    for fidelity in [Fidelity::Lossless, Fidelity::codec_quality(85.0)] {
        let pixels_rgb: Vec<rgb::Rgb<u8>> = (0..511 * 259)
            .map(|i| {
                let b = i * 3;
                rgb::Rgb::new(
                    ((b * 37 + b / 19 * 113) % 256) as u8,
                    (((b + 1) * 37 + (b + 1) / 19 * 113) % 256) as u8,
                    (((b + 2) * 37 + (b + 2) / 19 * 113) % 256) as u8,
                )
            })
            .collect();
        let input = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
            pixels_rgb,
            511,
            259,
            zenpixels::PixelFormat::RGB8_SRGB,
        )
        .unwrap();
        let mut encoder = JxlEncoderConfig::new()
            .with_fidelity(fidelity)
            .job()
            .animation_frame_encoder()
            .unwrap();
        encoder
            .push_frame_exact(input.as_view(), FrameDuration::from_millis(10), None)
            .unwrap();
        encoder
            .push_frame_exact(input.as_view(), FrameDuration::from_millis(20), None)
            .unwrap();
        let stop = PollLimit(std::sync::atomic::AtomicUsize::new(0));
        let pulse = StopOnly::borrowed(&stop);
        let err = encoder.finish(Some(&pulse)).unwrap_err();
        assert_eq!(
            err.error().category(),
            zencodec::errors::ErrorCategory::Stopped(enough::StopReason::Cancelled),
            "fidelity={fidelity:?}, polls={}",
            stop.0.load(std::sync::atomic::Ordering::Relaxed)
        );
        assert!(stop.0.load(std::sync::atomic::Ordering::Relaxed) > 8);
    }
}

#[test]
fn f32_transfer_layouts_encode_pq_hlg_and_bt709_and_reject_srgb() {
    use zencodec::encode::Encoder;
    use zenpixels::{
        AlphaMode, ColorSpace, HlgMode, PixelBuf, PixelFormat, Primaries, SampleLayout,
        SignalRange, Transfer,
    };

    let pixels_f32: Vec<rgb::Rgb<f32>> = (0..16 * 16)
        .map(|i| {
            let b = i * 3;
            rgb::Rgb::new(
                ((b % 251) as f32) / 255.0,
                (((b + 1) % 251) as f32) / 255.0,
                (((b + 2) % 251) as f32) / 255.0,
            )
        })
        .collect();

    for (primaries, transfer) in [
        (Primaries::Bt709, Transfer::Linear),
        (Primaries::Bt2020, Transfer::Pq),
        (Primaries::Bt2020, Transfer::Hlg(HlgMode::Scene)),
        (Primaries::Bt709, Transfer::Bt709),
    ] {
        let color = ColorSpace::rgb(
            primaries,
            transfer,
            SignalRange::Full,
            AlphaMode::None,
            None,
        );
        let fmt = PixelFormat::new(SampleLayout::RGBF32, color).unwrap();
        let buf = PixelBuf::from_typed::<rgb::Rgb<f32>>(pixels_f32.clone(), 16, 16, fmt).unwrap();
        let out = JxlEncoderConfig::new()
            .with_fidelity(Fidelity::codec_quality(85.0))
            .job()
            .encoder()
            .unwrap()
            .encode(buf.as_view())
            .unwrap();
        assert!(!out.data().is_empty());
    }

    // sRGB transfer on F32 is unsupported by jxl-encoder float layouts and rejected explicitly.
    let srgb_f32_color = ColorSpace::rgb(
        Primaries::Bt709,
        Transfer::Srgb,
        SignalRange::Full,
        AlphaMode::None,
        None,
    );
    let srgb_f32_fmt = PixelFormat::new(SampleLayout::RGBF32, srgb_f32_color).unwrap();
    let buf = PixelBuf::from_typed::<rgb::Rgb<f32>>(pixels_f32, 16, 16, srgb_f32_fmt).unwrap();
    assert!(
        JxlEncoderConfig::new()
            .with_fidelity(Fidelity::codec_quality(85.0))
            .job()
            .encoder()
            .unwrap()
            .encode(buf.as_view())
            .is_err()
    );
}

#[test]
fn out_of_grid_hdr_metadata_keeps_the_facade_error_and_allows_retry() {
    use zenjxl::JxlError;
    use zenpixels::{HdrMetadata, PixelFormat, PixelView, hdr::MasteringDisplay};

    let data = [17, 19, 23].repeat(8 * 8);
    let format = PixelFormat::RGB8_SRGB;
    let valid = PixelView::new(&data, 8, 8, 24, &format).unwrap();
    let mastering = MasteringDisplay::new(
        [[0.64, 0.33], [0.30, 0.60], [0.15, 0.06]],
        [0.3127, 0.3290],
        500_000.0,
        0.0,
    );
    let invalid = valid
        .clone()
        .with_hdr(HdrMetadata::new(None, Some(mastering)));
    let config = JxlEncoderConfig::new().with_fidelity(Fidelity::Lossless);
    let still_error = config.clone().job().encode(invalid.clone()).unwrap_err();
    let mut animation = config.job().animation_frame_encoder().unwrap();
    let duration = FrameDuration::from_millis(40);
    let animation_error = animation
        .push_frame_exact(invalid, duration, None)
        .unwrap_err();
    for error in [still_error, animation_error] {
        assert!(matches!(
            zencodec::find_cause::<JxlError>(&error),
            Some(JxlError::InvalidInput(message))
                if message == "HDR mastering display is outside the hCdR grid"
        ));
    }
    animation.push_frame_exact(valid, duration, None).unwrap();
    assert!(!animation.finish(None).unwrap().data().is_empty());
}
