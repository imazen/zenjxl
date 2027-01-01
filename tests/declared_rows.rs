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

#[test]
fn jxl_rejects_reduced_packing_narrow_range_and_premultiplied_and_canonicalizes_opaque_bgra() {
    use zenpixels::{AlphaMode, BitPacking, SampleLayout, SignalRange};

    let cfg = JxlEncoderConfig::new().with_fidelity(Fidelity::Lossless);

    // 1. Reduced-bit RGBX/BGRX must be rejected in both one-shot and row encoding.
    for (base_layout, base_fmt) in [
        (SampleLayout::RGBX8, PixelFormat::RGBX8_SRGB),
        (SampleLayout::BGRX8, PixelFormat::BGRX8_SRGB),
    ] {
        let reduced_layout = base_layout
            .try_with_packing(BitPacking::lsb(4).unwrap())
            .unwrap();
        let reduced_fmt = PixelFormat::new(reduced_layout, base_fmt.color().clone()).unwrap();
        let buf = vec![0x0Fu8; 4 * 4 * 4];
        let view = PixelView::new(&buf, 4, 4, 16, &reduced_fmt).unwrap();
        assert!(cfg.clone().job().encoder().unwrap().encode(view).is_err());
        let decl = EncodeDeclaration::new(4, 4, reduced_fmt);
        assert!(cfg.clone().job().plan_encode(&decl).is_err());
        assert!(cfg.clone().job().row_encoder(&decl).is_err());
    }

    // 2. Narrow-range RGBX/BGRX/RGB8 must be rejected in both one-shot and row encoding.
    for base_fmt in [
        PixelFormat::RGBX8_SRGB,
        PixelFormat::BGRX8_SRGB,
        PixelFormat::RGB8_SRGB,
    ] {
        let narrow_fmt = base_fmt.with_range(SignalRange::Narrow).unwrap();
        let bpp = narrow_fmt.layout().bytes_per_pixel();
        let buf = vec![128u8; 4 * 4 * bpp];
        let view = PixelView::new(&buf, 4, 4, 4 * bpp, &narrow_fmt).unwrap();
        assert!(cfg.clone().job().encoder().unwrap().encode(view).is_err());
        let decl = EncodeDeclaration::new(4, 4, narrow_fmt);
        assert!(cfg.clone().job().plan_encode(&decl).is_err());
        assert!(cfg.clone().job().row_encoder(&decl).is_err());
    }

    // 3. Premultiplied BGRA8/RGBA8 must be rejected in both one-shot and row encoding.
    for base_fmt in [PixelFormat::BGRA8_SRGB, PixelFormat::RGBA8_SRGB] {
        let premul_fmt = base_fmt.with_alpha(AlphaMode::Premultiplied).unwrap();
        let buf = vec![64u8; 4 * 4 * 4];
        let view = PixelView::new(&buf, 4, 4, 16, &premul_fmt).unwrap();
        assert!(cfg.clone().job().encoder().unwrap().encode(view).is_err());
        let decl = EncodeDeclaration::new(4, 4, premul_fmt);
        assert!(cfg.clone().job().plan_encode(&decl).is_err());
        assert!(cfg.clone().job().row_encoder(&decl).is_err());
    }

    // 4. Opaque BGRA8 with dirty alpha byte 0 must canonicalize alpha to 255 in both paths.
    let opaque_bgra = PixelFormat::BGRA8_SRGB
        .with_alpha(AlphaMode::Opaque)
        .unwrap();
    let mut dirty = Vec::with_capacity(4 * 4 * 4);
    for _ in 0..16 {
        dirty.extend_from_slice(&[7u8, 11, 100, 0]);
    }
    let oneshot = cfg
        .clone()
        .job()
        .encoder()
        .unwrap()
        .encode(PixelView::new(&dirty, 4, 4, 16, &opaque_bgra).unwrap())
        .unwrap()
        .into_vec();
    let decl = EncodeDeclaration::new(4, 4, opaque_bgra.clone());
    let mut row_enc = cfg.clone().job().row_encoder(&decl).unwrap();
    row_enc
        .push_rows(PixelView::new(&dirty, 4, 4, 16, &opaque_bgra).unwrap())
        .unwrap();
    let streamed = row_enc.finish().unwrap().into_vec();
    assert_eq!(oneshot, streamed);
    let dec = zenjxl::decode(&streamed, None, &[]).unwrap();
    let dec_bytes = dec.pixels.as_contiguous_bytes().unwrap();
    for px in dec_bytes.as_chunks::<4>().0 {
        assert_eq!(px, &[100, 11, 7, 255]);
    }

    // 5. Opaque BGRA8 one-shot must preserve attached HDR metadata and match
    //    both declared rows and a straight A=255 control byte-for-byte.
    let hdr = zenpixels::HdrMetadata::new(Some(zenpixels::ContentLightLevel::new(1000, 300)), None);
    let mut straight_clean = Vec::with_capacity(8 * 8 * 4);
    let mut opaque_dirty = Vec::with_capacity(8 * 8 * 4);
    for _ in 0..64 {
        straight_clean.extend_from_slice(&[7u8, 11, 100, 255]);
        opaque_dirty.extend_from_slice(&[7u8, 11, 100, 0]);
    }
    let opaque_view = PixelView::new(&opaque_dirty, 8, 8, 32, &opaque_bgra)
        .unwrap()
        .with_hdr(hdr.clone());
    let straight_view = PixelView::new(&straight_clean, 8, 8, 32, PixelFormat::BGRA8_SRGB)
        .unwrap()
        .with_hdr(hdr.clone());
    let oneshot_hdr = cfg
        .clone()
        .job()
        .encoder()
        .unwrap()
        .encode(opaque_view.clone())
        .unwrap()
        .into_vec();
    let straight_hdr = cfg
        .clone()
        .job()
        .encoder()
        .unwrap()
        .encode(straight_view)
        .unwrap()
        .into_vec();
    let decl_hdr = EncodeDeclaration::new(8, 8, opaque_bgra.clone())
        .with_pixel_metadata(zencodec::decode::RowMetadata::from_view(&opaque_view));
    let mut row_hdr = cfg.clone().job().row_encoder(&decl_hdr).unwrap();
    row_hdr.push_rows(opaque_view).unwrap();
    let streamed_hdr = row_hdr.finish().unwrap().into_vec();
    assert_eq!(oneshot_hdr, straight_hdr);
    assert_eq!(oneshot_hdr, streamed_hdr);
    assert!(
        oneshot_hdr.windows(4).any(|w| w == b"hCdR"),
        "one-shot opaque BGRA8 must preserve HDR hCdR box"
    );
}
