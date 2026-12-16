#![cfg(all(feature = "encode", feature = "decode", feature = "zencodec"))]
use zencodec::encode::{
    EncodeDeclaration, EncodeJob, Encoder, EncoderConfig, Fidelity, RowEncoder,
};
use zenjxl::{JxlDecoderConfig, JxlEncoderConfig};
use zenpixels::{PixelFormat, PixelView};

#[test]
fn jxl_admits_declared_rows_and_preserves_padded_input() {
    for desc in [
        PixelFormat::RGB8_SRGB,
        PixelFormat::RGBA8_SRGB,
        PixelFormat::RGBX8_SRGB,
        PixelFormat::BGRX8_SRGB,
    ] {
        let data: Vec<u8> = (0..96).map(|n| (n * 13) as u8).collect();
        let image = || PixelView::new(&data, 5, 4, 24, &desc).unwrap();
        for lossless in [true, false] {
            let cfg = if lossless {
                JxlEncoderConfig::new().with_fidelity(Fidelity::Lossless)
            } else {
                JxlEncoderConfig::new()
            };
            let expected = cfg
                .clone()
                .job()
                .encoder()
                .unwrap()
                .encode(image())
                .unwrap()
                .into_vec();
            assert!(
                cfg.clone()
                    .job()
                    .row_encoder(&EncodeDeclaration::new(0, 4, desc.clone()))
                    .is_err()
            );
            let decl = EncodeDeclaration::new(5, 4, desc.clone());
            let mut enc = cfg.clone().job().row_encoder(&decl).unwrap();
            assert_eq!(enc.plan().timing, zencodec::encode::OutputTiming::AT_FINISH);
            assert!(
                enc.push_rows(PixelView::new(&data, 4, 1, 24, &desc).unwrap())
                    .is_err()
            );
            for y in [0, 2] {
                enc.push_rows(PixelView::new(&data[y * 24..], 5, 2, 24, &desc).unwrap())
                    .unwrap();
            }
            assert!(
                enc.push_rows(PixelView::new(&data, 5, 1, 24, &desc).unwrap())
                    .is_err()
            );
            assert_eq!(enc.finish().unwrap().into_vec(), expected);
            let mut enc = cfg.clone().job().row_encoder(&decl).unwrap();
            enc.push_rows(PixelView::new(&data, 5, 1, 24, &desc).unwrap())
                .unwrap();
            assert!(enc.finish().is_err());
            zencodec_testkit::check_streaming_output_honesty(
                cfg,
                JxlDecoderConfig::new(),
                &zencodec_testkit::TestImage::rgb8_gradient(5, 4),
            )
            .unwrap();
        }
    }
}

#[test]
fn declared_jxl_keeps_timeout_reasons_at_each_row_boundary() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use zencodec::how_far::{Child, Execution, PhaseSpec, PlanError, Pulse, Report};
    struct Deadline(Arc<AtomicBool>);
    impl enough::Stop for Deadline {
        fn check(&self) -> Result<(), enough::StopReason> {
            if self.0.load(Ordering::Relaxed) {
                Err(enough::StopReason::TimedOut)
            } else {
                Ok(())
            }
        }
    }
    impl Report for Deadline {
        fn advance(&self, _: u64) {}
    }
    impl Pulse for Deadline {
        fn split(&self, _: Execution, _: &[PhaseSpec<'_>]) -> Result<Vec<Child<'_>>, PlanError> {
            Err(PlanError::Unsupported)
        }
    }
    for stage in 0..3 {
        let expired = Arc::new(AtomicBool::new(false));
        let desc = PixelFormat::RGB8_SRGB;
        let decl = EncodeDeclaration::new(1, 1, desc.clone());
        let job = JxlEncoderConfig::new()
            .with_fidelity(Fidelity::Lossless)
            .job()
            .with_pulse(zencodec::SharedPulse::new(Deadline(expired.clone())));
        let err = if stage == 0 {
            expired.store(true, Ordering::Relaxed);
            job.row_encoder(&decl).err().unwrap()
        } else {
            let mut e = job.row_encoder(&decl).unwrap();
            if stage > 1 {
                e.push_rows(PixelView::new(&[1, 2, 3], 1, 1, 3, &desc).unwrap())
                    .unwrap();
            }
            expired.store(true, Ordering::Relaxed);
            match stage {
                1 => e
                    .push_rows(PixelView::new(&[1, 2, 3], 1, 1, 3, &desc).unwrap())
                    .unwrap_err(),
                _ => e.finish().unwrap_err(),
            }
        };
        assert_eq!(
            err.error().category(),
            zencodec::ErrorCategory::Stopped(enough::StopReason::TimedOut)
        );
    }
}

#[test]
fn declared_depth_rejects_off_grid_rows_without_accepting_them() {
    use zenpixels::{ExactDepth, SampleType, SignalRange};

    let format = PixelFormat::RGB8_SRGB;
    let grid = ExactDepth::new(SampleType::U8, SignalRange::Full, 1, 8).unwrap();
    let declaration = EncodeDeclaration::new(2, 1, format.clone()).with_exact_depth(grid);
    let job = JxlEncoderConfig::new()
        .with_fidelity(Fidelity::Lossless)
        .job();
    let plan = job.plan_encode(&declaration).unwrap();
    let mut rows = job.row_encoder(&declaration).unwrap();
    plan.validate_started(rows.plan()).unwrap();
    let off_grid = PixelView::new(&[0, 0, 0, 255, 254, 255], 2, 1, 6, &format).unwrap();
    assert!(rows.push_rows(off_grid).is_err());
    let mut rows = JxlEncoderConfig::new()
        .with_fidelity(Fidelity::Lossless)
        .job()
        .row_encoder(&declaration)
        .unwrap();
    let on_grid = [0, 0, 0, 255, 255, 255];
    rows.push_rows(PixelView::new(&on_grid, 2, 1, 6, &format).unwrap())
        .unwrap();
    let encoded = rows.finish().unwrap();
    let decoded = zenjxl::decode(encoded.data(), None, &[]).unwrap();
    assert_eq!(
        decoded.pixels.as_contiguous_bytes(),
        Some(on_grid.as_slice())
    );
}
