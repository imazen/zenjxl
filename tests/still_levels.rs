//! Explicit primary-still admission with the native decoder's Level 5 guard.
#![cfg(all(feature = "zencodec", feature = "decode", feature = "encode"))]

use std::{
    borrow::Cow,
    num::NonZeroU64,
    sync::atomic::{AtomicUsize, Ordering},
};

use zencodec::decode::{AnimationFrameDecoder, Decode, DecodeJob, DecoderConfig};
use zencodec::encode::{EncodeJob, Encoder, EncoderConfig, Fidelity};
use zencodec::errors::{ErrorCategory, LimitKind, ResourceError};
use zencodec::how_far::{Stop, StopOnly, StopReason};
use zencodec::{ResourceLimits, SharedPulse, ThreadingPolicy};
use zenjxl::{JxlCodestreamLevel, JxlDecoderConfig, JxlEncoderConfig, JxlError};
use zenpixels::{PixelBuf, PixelFormat, SampleType};

fn f32_still() -> Vec<u8> {
    let pixels = (0..32 * 16)
        .map(|i| rgb::Rgb {
            r: 4.0 * (i % 32) as f32 / 31.0,
            g: 2.0 * (i / 32) as f32 / 15.0,
            b: 0.25,
        })
        .collect();
    let buffer = PixelBuf::from_typed(pixels, 32, 16, PixelFormat::RGBF32_LINEAR).unwrap();
    JxlEncoderConfig::new()
        .with_fidelity(Fidelity::codec_quality(95.0))
        .job()
        .encoder()
        .unwrap()
        .encode(buffer.as_view())
        .unwrap()
        .into_vec()
}

fn level10() -> JxlDecoderConfig {
    JxlDecoderConfig::new().with_max_still_codestream_level(JxlCodestreamLevel::Level10)
}

#[test]
fn level10_probe_output_and_decode_agree_while_level5_refuses() {
    let data = f32_still();
    let strict = JxlDecoderConfig::new().job();
    for error in [
        strict.probe(&data).unwrap_err(),
        strict.output_info(&data).unwrap_err(),
        strict
            .decoder(Cow::Borrowed(&data), &[])
            .unwrap()
            .decode()
            .unwrap_err(),
    ] {
        assert!(
            matches!(
                zencodec::find_cause::<JxlError>(&error),
                Some(JxlError::Decode(jxl::api::Error::LimitExceeded {
                    resource: "bits_per_sample",
                    actual: 32,
                    limit: 16,
                }))
            ),
            "{error:?}"
        );
    }
    let level5_still = include_bytes!("fixtures/orientation5_transpose.jxl");
    assert!(JxlDecoderConfig::new().job().probe(level5_still).is_ok());

    let job = level10().job();
    let header = job.probe(&data).unwrap();
    let predicted = job.output_info(&data).unwrap();
    let decoded = job
        .decoder(Cow::Borrowed(&data), &[])
        .unwrap()
        .decode()
        .unwrap();
    assert_eq!((header.width, header.height), (32, 16));
    assert_eq!(header.source_color.bit_depth, Some(32));
    assert_eq!(
        (predicted.width, predicted.height),
        (decoded.width(), decoded.height())
    );
    assert_eq!(&predicted.native_format, decoded.pixels().format());
    assert_eq!(predicted.native_format.layout().sample(), SampleType::F32);
}

#[test]
fn animation_opt_in_does_not_widen_still_admission() {
    let config = JxlDecoderConfig::new().with_level10_animation(NonZeroU64::new(2).unwrap());
    let data = f32_still();
    let error = config.clone().job().probe(&data).unwrap_err();
    let as_animation = config
        .clone()
        .job()
        .animation_frame_decoder(Cow::Borrowed(&data), &[])
        .err()
        .unwrap();
    for error in [error, as_animation] {
        assert!(matches!(
            zencodec::find_cause::<JxlError>(&error),
            Some(JxlError::Decode(jxl::api::Error::LimitExceeded {
                resource: "bits_per_sample",
                actual: 32,
                limit: 16,
            }))
        ));
    }

    let level5 = include_bytes!("fixtures/orientation5_transpose.jxl");
    let mut decoder = config
        .job()
        .animation_frame_decoder(Cow::Borrowed(level5), &[])
        .unwrap();
    assert!(decoder.render_next_frame_owned(None).unwrap().is_some());
    assert!(decoder.render_next_frame_owned(None).unwrap().is_none());
}

#[test]
fn level10_retains_caller_geometry_input_pixel_and_memory_caps() {
    let data = f32_still();
    for (limits, expected) in [
        (ResourceLimits::none().with_max_width(31), LimitKind::Width),
        (
            ResourceLimits::none().with_max_input_bytes(data.len() as u64 - 1),
            LimitKind::InputSize,
        ),
    ] {
        let error = level10()
            .job()
            .with_limits(limits)
            .probe(&data)
            .unwrap_err();
        assert_eq!(
            error.error().category(),
            ErrorCategory::Resource(ResourceError::Limits(expected))
        );
        let result = level10()
            .job()
            .with_limits(limits)
            .decoder(Cow::Borrowed(&data), &[])
            .and_then(|decoder| decoder.decode());
        assert_eq!(
            result.unwrap_err().error().category(),
            ErrorCategory::Resource(ResourceError::Limits(expected))
        );
    }
    let decode = |limits| {
        level10()
            .job()
            .with_limits(limits)
            .decoder(Cow::Borrowed(&data), &[])
            .unwrap()
            .decode()
    };
    let pixels = decode(ResourceLimits::none().with_max_pixels(511)).unwrap_err();
    assert!(matches!(
        zencodec::find_cause::<JxlError>(&pixels),
        Some(JxlError::Decode(jxl::api::Error::LimitExceeded {
            resource: "pixels",
            actual: 512,
            limit: 511,
        }))
    ));
    let memory = decode(ResourceLimits::none().with_max_memory(1)).unwrap_err();
    assert_eq!(
        memory.error().category(),
        ErrorCategory::Resource(ResourceError::Limits(LimitKind::Memory))
    );
}

#[test]
fn level10_memory_budget_includes_the_owned_output_frame() {
    use jxl::api::{
        Endianness, JxlColorType, JxlDataFormat, JxlDecoder, JxlDecoderLimits, JxlDecoderOptions,
        JxlOutputBuffer, JxlPixelFormat, ProcessingResult,
    };

    let data = f32_still();
    let preferred = [PixelFormat::RGBF32_LINEAR];
    let stride = 32 * 3 * size_of::<f32>();
    let output_bytes = stride * 16;
    let native_fits = |budget| {
        let limits = JxlDecoderLimits::default()
            .with_max_codestream_level(JxlCodestreamLevel::Level10)
            .with_max_memory_bytes(budget);
        let options = JxlDecoderOptions::default()
            .with_limits(limits)
            .with_parallel(false);
        let mut input = data.as_slice();
        let Ok(ProcessingResult::Complete { result: mut native }) =
            JxlDecoder::new(options).process(&mut input)
        else {
            return false;
        };
        native.set_pixel_format(JxlPixelFormat {
            color_type: JxlColorType::Rgb,
            color_data_format: Some(JxlDataFormat::F32 {
                endianness: Endianness::native(),
            }),
            extra_channel_format: Vec::new(),
        });
        let Ok(ProcessingResult::Complete { result: frame }) = native.process(&mut input) else {
            return false;
        };
        let mut pixels = vec![0; output_bytes];
        matches!(
            frame.process(
                &mut input,
                &mut [JxlOutputBuffer::new(&mut pixels, 16, stride)]
            ),
            Ok(ProcessingResult::Complete { .. })
        )
    };
    let decode = |budget| {
        level10()
            .job()
            .with_limits(
                ResourceLimits::none()
                    .with_threading(ThreadingPolicy::Sequential)
                    .with_max_memory(budget),
            )
            .decoder(Cow::Borrowed(&data), &preferred)
            .and_then(|decoder| decoder.decode())
    };
    let (mut low, mut high) = (0, 16 << 20);
    assert!(native_fits(high));
    while low + 1 < high {
        let middle = low + (high - low) / 2;
        if native_fits(middle) {
            high = middle;
        } else {
            low = middle;
        }
    }
    let baseline = decode(16 << 20).unwrap();
    let pixels = baseline.pixels().to_contiguous_bytes().unwrap();
    assert_eq!(pixels.len(), output_bytes);
    let budget = high + output_bytes as u64;
    let error = decode(budget - 1).unwrap_err();
    assert_eq!(
        error.error().category(),
        ErrorCategory::Resource(ResourceError::Limits(LimitKind::Memory))
    );
    let actual = decode(budget).unwrap();
    assert_eq!(actual.pixels().to_contiguous_bytes().unwrap(), pixels);
}

#[test]
fn decode_ignores_encode_only_output_budget() {
    let wide = f32_still();
    let strict = include_bytes!("fixtures/orientation5_transpose.jxl").as_slice();
    for (config, data) in [
        (JxlDecoderConfig::new(), strict),
        (level10(), wide.as_slice()),
    ] {
        let decode = |limits| {
            config
                .clone()
                .job()
                .with_limits(limits)
                .decoder(Cow::Borrowed(data), &[])
                .unwrap()
                .decode()
                .unwrap()
        };
        let unrestricted = decode(ResourceLimits::none());
        let capped = decode(ResourceLimits::none().with_max_output(1));
        assert_eq!(capped.pixels().format(), unrestricted.pixels().format());
        let unrestricted_pixels = unrestricted.pixels();
        let expected = unrestricted_pixels.to_contiguous_bytes().unwrap();
        assert!(expected.len() > 1);
        assert_eq!(capped.pixels().to_contiguous_bytes().unwrap(), expected);
    }
}

#[test]
fn level10_preserves_stop_reasons_across_header_and_pixel_work() {
    struct StopAfterChecks(AtomicUsize, usize, StopReason);
    impl Stop for StopAfterChecks {
        fn check(&self) -> Result<(), StopReason> {
            if self.0.fetch_add(1, Ordering::Relaxed) < self.1 {
                Ok(())
            } else {
                Err(self.2)
            }
        }
    }

    let data = f32_still();
    for reason in [StopReason::Cancelled, StopReason::TimedOut] {
        let pulse = |allowed| {
            SharedPulse::new(StopOnly::new(StopAfterChecks(
                AtomicUsize::new(0),
                allowed,
                reason,
            )))
        };
        let probe = level10()
            .job()
            .with_pulse(pulse(1))
            .probe(&data)
            .unwrap_err();
        assert_eq!(probe.error().category(), ErrorCategory::Stopped(reason));
        for allowed in [1, 2] {
            let error = level10()
                .job()
                .with_pulse(pulse(allowed))
                .decoder(Cow::Borrowed(&data), &[])
                .unwrap()
                .decode()
                .unwrap_err();
            assert_eq!(error.error().category(), ErrorCategory::Stopped(reason));
        }
    }
}

#[test]
fn level10_probe_reads_trailing_compressed_exif() {
    const EXIF: &[u8] = b"II*\0\x08\0\0\0\0\0\0\0\0\0";
    // Brotli-compressed four-byte Exif offset followed by EXIF.
    const BROTLI: &[u8] = &[
        0x1b, 0x11, 0x00, 0x00, 0xa4, 0x01, 0x92, 0x54, 0x10, 0x86, 0x41, 0x81, 0x00, 0x75, 0x03,
    ];
    let mut data = f32_still();
    assert!(zenjxl::is_container(&data));
    data.extend_from_slice(&(12 + BROTLI.len() as u32).to_be_bytes());
    data.extend_from_slice(b"brobExif");
    data.extend_from_slice(BROTLI);

    let decoded = level10()
        .job()
        .decoder(Cow::Borrowed(&data), &[])
        .unwrap()
        .decode()
        .unwrap();
    assert_eq!(decoded.metadata().exif.as_deref(), Some(EXIF));
    let info = zenjxl::probe_still_with_level(&data, JxlCodestreamLevel::Level10).unwrap();
    assert_eq!((info.width, info.height), (32, 16));
    assert_eq!(info.exif.as_deref(), Some(EXIF));
    assert!(zenjxl::probe(&data).is_err());
}
