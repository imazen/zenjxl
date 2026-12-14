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
