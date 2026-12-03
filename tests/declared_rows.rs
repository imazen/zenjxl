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
