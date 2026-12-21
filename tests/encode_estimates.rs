#![cfg(all(feature = "encode", feature = "zencodec"))]

use zencodec::animation::FrameDuration;
use zencodec::encode::{AnimationFrameEncoder, Effort, EncodeJob, EncoderConfig, Fidelity};
use zencodec::errors::{ErrorCategory, LimitKind, ResourceError};
use zencodec::estimate::{ComputeEnvironment, ImageCharacteristics};
use zencodec::{ResourceLimits, ThreadingPolicy};
use zenjxl::JxlEncoderConfig;
use zenpixels::{PixelFormat, PixelView};

fn rgb(width: u32, height: u32, frame: u32) -> Vec<u8> {
    (0..height)
        .flat_map(|y| {
            (0..width).flat_map(move |x| {
                [
                    (17 * x + 7 * y + frame * 13) as u8,
                    ((5 * x) ^ (3 * y + frame * 11)) as u8,
                    (x ^ y ^ (frame * 67)) as u8,
                ]
            })
        })
        .collect()
}

#[test]
fn encode_estimate_scales_only_when_parallel_is_enabled() {
    let config = JxlEncoderConfig::new().with_fidelity(Fidelity::Lossless);
    let image = ImageCharacteristics::new(640, 480, PixelFormat::RGB8_SRGB);
    let one_core = ComputeEnvironment::conservative();
    let serial = config.estimate_encode_resources(&image, &one_core);
    let four_cores = config.estimate_encode_resources(&image, &one_core.with_cores(4));

    assert_eq!(
        serial.threading().unwrap().is_parallel(),
        cfg!(feature = "parallel")
    );
    assert_eq!(
        serial.peak_memory_bytes_est(),
        four_cores.peak_memory_bytes_est()
    );
    if cfg!(feature = "parallel") {
        assert!(four_cores.wall_ms().unwrap() < serial.wall_ms().unwrap());
    } else {
        assert_eq!(serial, four_cores);
    }
}

#[test]
fn adaptive_stills_replay_at_the_reported_effort() {
    let config = JxlEncoderConfig::new().with_fidelity(Fidelity::Lossless);
    let adaptive = config
        .clone()
        .try_with_effort(Effort::Adaptive(0.1))
        .unwrap();
    for (width, height, expected_effort) in [(160, 120, 8), (640, 480, 4)] {
        let format = PixelFormat::RGB8_SRGB;
        let image = ImageCharacteristics::new(width, height, format.clone());
        let effort = adaptive
            .try_resolve_operating_point(&image)
            .unwrap()
            .effective_effort()
            .unwrap();
        assert_eq!(effort, Effort::CodecSpecific(expected_effort));
        let pixels = rgb(width, height, 0);
        let view = PixelView::new(&pixels, width, height, width as usize * 3, &format).unwrap();
        let limits = ResourceLimits::none().with_threading(ThreadingPolicy::Sequential);
        let encode = |config: JxlEncoderConfig| {
            config
                .job()
                .with_limits(limits)
                .encode(view.clone())
                .unwrap()
                .into_vec()
        };
        let actual = encode(adaptive.clone());
        assert_eq!(
            actual,
            encode(config.clone().try_with_effort(effort).unwrap()),
        );
        assert_ne!(
            actual,
            encode(
                config
                    .clone()
                    .try_with_effort(Effort::CodecSpecific(expected_effort + 1))
                    .unwrap()
            ),
        );
    }
}

#[test]
fn animation_estimate_includes_retained_frames() {
    let (width, height, frame_count) = (160, 120, 7);
    let format = PixelFormat::RGB8_SRGB;
    let still = ImageCharacteristics::new(width, height, format.clone());
    let animation = still.clone().with_frame_count(frame_count);
    let environment = ComputeEnvironment::conservative();
    let config = JxlEncoderConfig::new()
        .with_fidelity(Fidelity::Lossless)
        .try_with_effort(Effort::CodecSpecific(5))
        .unwrap();
    let still_estimate = config.estimate_encode_resources(&still, &environment);
    let animation_estimate = config.estimate_encode_resources(&animation, &environment);
    let retained = still.uncompressed_frame_bytes() * u64::from(frame_count);
    let still_cap = still_estimate.peak_memory_bytes_est().unwrap();
    let animation_cap = animation_estimate.peak_memory_bytes_est().unwrap();
    assert_eq!(animation_cap, still_cap + retained);
    assert_eq!(
        animation_estimate.peak_memory_bytes_max().unwrap(),
        still_estimate.peak_memory_bytes_max().unwrap() + retained
    );
    let padded = ImageCharacteristics::new(width, height, PixelFormat::RGBX8_SRGB)
        .with_frame_count(frame_count);
    assert_eq!(
        config.estimate_encode_resources(&padded, &environment),
        animation_estimate
    );
    assert!(
        animation_estimate.wall_ms().unwrap()
            >= still_estimate.wall_ms().unwrap() * u64::from(frame_count)
    );

    let encode = |cap: u64, config: JxlEncoderConfig| {
        let limits = ResourceLimits::none()
            .with_threading(ThreadingPolicy::Sequential)
            .with_max_memory(cap);
        let mut encoder = config
            .job()
            .with_limits(limits)
            .animation_frame_encoder()
            .unwrap();
        encoder
            .begin(width, height, format.clone(), Some(frame_count))
            .unwrap();
        for i in 0..frame_count {
            let pixels = rgb(width, height, i);
            let frame =
                PixelView::new(&pixels, width, height, width as usize * 3, &format).unwrap();
            encoder
                .push_frame_exact(frame, FrameDuration::from_millis(40), None)
                .unwrap();
        }
        encoder.finish(None)
    };
    assert_eq!(
        encode(animation_cap - 1, config.clone())
            .unwrap_err()
            .error()
            .category(),
        ErrorCategory::Resource(ResourceError::Limits(LimitKind::Memory))
    );
    let adaptive = config
        .clone()
        .try_with_effort(Effort::Adaptive(0.1))
        .unwrap();
    assert_eq!(
        adaptive
            .try_resolve_operating_point(&animation)
            .unwrap()
            .effective_effort(),
        Some(Effort::CodecSpecific(5))
    );
    assert_eq!(
        encode(animation_cap, adaptive).unwrap().data(),
        encode(animation_cap, config).unwrap().data()
    );
}

#[test]
fn native_still_admission_preserves_the_facade_result() {
    use zenjxl::{EncodeAdmission, LosslessConfig, PixelLayout, ResolvedEncodeJob};

    let (width, height) = (259, 263);
    let pixels = rgb(width, height, 0);
    let memory_cap = 31_186_941;
    let native_limits = jxl_encoder::Limits::new().with_max_memory_bytes(memory_cap);
    let native = LosslessConfig::new().with_effort(7).with_threads(1);
    let resolved: ResolvedEncodeJob<'_> = native
        .encode_request(width, height, PixelLayout::Rgb8)
        .with_limits(&native_limits)
        .resolve()
        .unwrap();
    let admission: EncodeAdmission = *resolved.admission();
    assert_eq!(admission.dimensions(), (width, height));
    assert_eq!(admission.effort(), 7);
    assert_eq!(admission.requested_threads(), 1);
    assert_eq!(admission.effective_threads(), 1);
    assert_eq!(admission.memory_cap(), memory_cap);
    assert!(admission.uses_sectioned_tree_estimate());
    let bound = resolved.encode(&pixels).unwrap();
    assert_eq!(
        bound.stats().estimated_peak_bytes(),
        admission.estimated_peak_bytes()
    );

    let facade = JxlEncoderConfig::new()
        .with_fidelity(Fidelity::Lossless)
        .try_with_effort(Effort::CodecSpecific(7))
        .unwrap();
    let format = PixelFormat::RGB8_SRGB;
    let view = PixelView::new(&pixels, width, height, width as usize * 3, &format).unwrap();
    let limits = ResourceLimits::none()
        .with_threading(ThreadingPolicy::Sequential)
        .with_max_memory(memory_cap);
    let encoded = facade.job().with_limits(limits).encode(view).unwrap();
    assert_eq!(encoded.data(), bound.data().unwrap());
}

#[test]
fn a_single_native_timeout_keeps_the_facade_error() {
    use core::sync::atomic::{AtomicUsize, Ordering};
    use enough::{Stop, StopReason};
    use zencodec::{SharedPulse, how_far::StopOnly};
    use zenjxl::JxlError;

    struct Deadline(AtomicUsize);

    impl Stop for Deadline {
        fn check(&self) -> Result<(), StopReason> {
            if self.0.fetch_add(1, Ordering::Relaxed) == 1 {
                return Err(StopReason::TimedOut);
            }
            Ok(())
        }
    }

    let format = PixelFormat::RGB8_SRGB;
    let pixels = PixelView::new(&[29, 31, 37], 1, 1, 3, &format).unwrap();
    let error = JxlEncoderConfig::new()
        .job()
        .with_pulse(SharedPulse::new(StopOnly::new(Deadline(AtomicUsize::new(
            0,
        )))))
        .encode(pixels)
        .unwrap_err();
    assert_eq!(error.error().codec(), Some("zenjxl"));
    assert_eq!(
        error.error().category(),
        ErrorCategory::Stopped(StopReason::TimedOut)
    );
    assert!(matches!(
        zencodec::find_cause::<JxlError>(&error),
        Some(JxlError::Cancelled(StopReason::TimedOut))
    ));
}
