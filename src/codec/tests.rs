#[cfg(any(feature = "encode", feature = "decode"))]
use super::*;
#[cfg(feature = "decode")]
use alloc::borrow::Cow;
#[cfg(any(feature = "encode", feature = "decode"))]
use alloc::vec;
#[cfg(feature = "encode")]
use alloc::vec::Vec;

#[cfg(feature = "encode")]
#[test]
fn encoder_config_defaults() {
    use zencodec::encode::EncoderConfig;
    let config = JxlEncoderConfig::new();
    assert_eq!(JxlEncoderConfig::format(), ImageFormat::Jxl);
    assert!(!JxlEncoderConfig::supported_pixel_formats().is_empty());
    assert!(config.resolved_target_fidelity().is_none());
    assert!(config.generic_effort().is_none());
    assert!(config.lossy_config().is_some());
}

#[cfg(feature = "encode")]
#[test]
fn encoder_config_quality_effort() {
    use zencodec::encode::{EncoderConfig, Fidelity};
    let config = JxlEncoderConfig::new()
        .with_fidelity(Fidelity::codec_quality(85.0))
        .with_generic_effort(7);
    assert_eq!(
        config.resolved_target_fidelity(),
        Some(Fidelity::codec_quality(85.0))
    );
    assert_eq!(config.generic_effort(), Some(7));
}

#[cfg(feature = "encode")]
#[test]
fn encoder_config_lossless() {
    use zencodec::encode::{EncoderConfig, Fidelity};
    let config = JxlEncoderConfig::new().with_fidelity(Fidelity::Lossless);
    assert_eq!(config.resolved_target_fidelity(), Some(Fidelity::Lossless));
    assert!(config.lossless_config().is_some());
    assert!(config.lossy_config().is_none());
}

#[cfg(feature = "encode")]
#[test]
fn fidelity_targets_roundtrip() {
    use zencodec::encode::{EncoderConfig, Fidelity};

    // Native modular lossless.
    let ll = JxlEncoderConfig::new().with_fidelity(Fidelity::Lossless);
    assert_eq!(ll.resolved_target_fidelity(), Some(Fidelity::Lossless));
    assert!(ll.lossless_config().is_some());

    // Native VarDCT butteraugli distance round-trips as itself.
    let bt = JxlEncoderConfig::new().with_fidelity(Fidelity::butteraugli(2.0));
    assert_eq!(
        bt.resolved_target_fidelity(),
        Some(Fidelity::butteraugli(2.0))
    );
    assert!(bt.lossy_config().is_some());

    // Codec quality dial round-trips as itself.
    let cq = JxlEncoderConfig::new().with_fidelity(Fidelity::codec_quality(80.0));
    assert_eq!(
        cq.resolved_target_fidelity(),
        Some(Fidelity::codec_quality(80.0))
    );

    // No native SSIM2 in jxl: the score maps onto the quality dial and is
    // reported as codec_quality (honest that no SSIM2 convergence happened).
    let s2 = JxlEncoderConfig::new().with_fidelity(Fidelity::ssim2(90.0));
    assert_eq!(
        s2.resolved_target_fidelity(),
        Some(Fidelity::codec_quality(90.0))
    );
}

#[cfg(feature = "encode")]
#[test]
fn quality_sets_correct_distance() {
    use zencodec::encode::{EncoderConfig, Fidelity};
    // Generic quality 90 is calibrated to JXL-native ~84.2,
    // which maps to butteraugli distance via quality_to_distance().
    let config = JxlEncoderConfig::new().with_fidelity(Fidelity::codec_quality(90.0));
    let calibrated = calibrated_jxl_quality(90.0);
    let expected_distance = quality_to_distance(calibrated);
    let lossy = config.lossy_config().unwrap();
    assert!(
        (lossy.distance() - expected_distance).abs() < 0.001,
        "expected distance {expected_distance}, got {}",
        lossy.distance()
    );
}

#[cfg(all(feature = "encode", feature = "decode"))]
#[test]
fn roundtrip_rgb8() {
    use zencodec::decode::Decode;
    use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

    let width = 64u32;
    let height = 64u32;
    let pixels: Vec<rgb::Rgb<u8>> = (0..width * height)
        .map(|i| {
            let v = (i % 256) as u8;
            rgb::Rgb { r: v, g: v, b: v }
        })
        .collect();
    let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
        pixels,
        width,
        height,
        zenpixels::PixelFormat::RGB8_SRGB,
    )
    .unwrap();

    let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
    let encoder = config.job().encoder().unwrap();
    let output = encoder.encode(buf.as_view()).unwrap();

    assert!(!output.data().is_empty());
    assert_eq!(output.format(), ImageFormat::Jxl);

    // Decode back
    use zencodec::decode::{DecodeJob, DecoderConfig};
    let dec_config = JxlDecoderConfig::new();
    let decoder = dec_config
        .job()
        .decoder(Cow::Borrowed(output.data()), &[])
        .unwrap();
    let decoded = decoder.decode().unwrap();
    assert_eq!(decoded.width(), width);
    assert_eq!(decoded.height(), height);
}

#[cfg(all(feature = "encode", feature = "decode"))]
#[test]
fn roundtrip_rgba8() {
    use zencodec::decode::Decode;
    use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

    let width = 32u32;
    let height = 32u32;
    let pixels: Vec<rgb::Rgba<u8>> = (0..width * height)
        .map(|i| {
            let v = (i % 256) as u8;
            rgb::Rgba {
                r: v,
                g: v,
                b: v,
                a: 255,
            }
        })
        .collect();
    let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgba<u8>>(
        pixels,
        width,
        height,
        zenpixels::PixelFormat::RGBA8_SRGB,
    )
    .unwrap();

    let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
    let encoder = config.job().encoder().unwrap();
    let output = encoder.encode(buf.as_view()).unwrap();

    assert!(!output.data().is_empty());

    use zencodec::decode::{DecodeJob, DecoderConfig};
    let dec_config = JxlDecoderConfig::new();
    let decoder = dec_config
        .job()
        .decoder(Cow::Borrowed(output.data()), &[])
        .unwrap();
    let decoded = decoder.decode().unwrap();
    assert_eq!(decoded.width(), width);
    assert_eq!(decoded.height(), height);
}

#[cfg(feature = "encode")]
#[test]
fn supported_descriptors_includes_rgbx_and_bgrx() {
    use zencodec::encode::EncoderConfig;
    let desc = JxlEncoderConfig::supported_pixel_formats();
    assert!(
        desc.contains(&zenpixels::PixelFormat::RGBX8_SRGB),
        "RGBX8_SRGB must be in supported_pixel_formats"
    );
    assert!(
        desc.contains(&zenpixels::PixelFormat::BGRX8_SRGB),
        "BGRX8_SRGB must be in supported_pixel_formats"
    );
}

#[cfg(all(feature = "encode", feature = "decode"))]
#[test]
fn encode_rgbx8_roundtrip() {
    use zencodec::decode::Decode;
    use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
    use zenpixels::PixelView;

    let w = 16u32;
    let h = 16u32;
    let mut buf = Vec::with_capacity((w * h * 4) as usize);
    for _ in 0..(w * h) {
        buf.extend_from_slice(&[255, 128, 0, 0x13]);
    }
    let slice = PixelView::new(
        &buf,
        w,
        h,
        (w * 4) as usize,
        &zenpixels::formats::RGBX8_SRGB,
    )
    .unwrap();

    let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
    let encoder = config.job().encoder().unwrap();
    let output = encoder.encode(slice).unwrap();
    assert!(!output.data().is_empty());

    // Verify decode back to RGB (no alpha channel expected).
    use zencodec::decode::{DecodeJob, DecoderConfig};
    let dec = JxlDecoderConfig::new();
    let decoder = dec
        .job()
        .decoder(Cow::Borrowed(output.data()), &[])
        .unwrap();
    let decoded = decoder.decode().unwrap();
    assert_eq!(decoded.width(), w);
    assert_eq!(decoded.height(), h);
}

#[cfg(all(feature = "encode", feature = "decode"))]
#[test]
fn encode_bgrx8_roundtrip() {
    use zencodec::decode::Decode;
    use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
    use zenpixels::PixelView;

    let w = 16u32;
    let h = 16u32;
    let mut buf = Vec::with_capacity((w * h * 4) as usize);
    for _ in 0..(w * h) {
        // BGR order with padding: B=0, G=128, R=255, pad
        buf.extend_from_slice(&[0, 128, 255, 0x42]);
    }
    let slice = PixelView::new(
        &buf,
        w,
        h,
        (w * 4) as usize,
        &zenpixels::formats::BGRX8_SRGB,
    )
    .unwrap();

    let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
    let encoder = config.job().encoder().unwrap();
    let output = encoder.encode(slice).unwrap();
    assert!(!output.data().is_empty());

    use zencodec::decode::{DecodeJob, DecoderConfig};
    let dec = JxlDecoderConfig::new();
    let decoder = dec
        .job()
        .decoder(Cow::Borrowed(output.data()), &[])
        .unwrap();
    let decoded = decoder.decode().unwrap();
    assert_eq!(decoded.width(), w);
    assert_eq!(decoded.height(), h);
}

#[cfg(all(feature = "encode", feature = "decode"))]
#[test]
fn encode_rgbx8_smaller_than_rgba() {
    // RGBX8 encodes as 3-channel RGB; an RGBA8 encode of the same data
    // with non-opaque alpha bytes stored in byte 3 would be larger or
    // different. Confirm RGBX output matches RGB output byte-for-byte.
    use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
    use zenpixels::PixelView;

    let w = 16u32;
    let h = 16u32;
    let mut rgbx = Vec::with_capacity((w * h * 4) as usize);
    let mut rgb = Vec::with_capacity((w * h * 3) as usize);
    for i in 0..(w * h) {
        let r = (i & 0xff) as u8;
        let g = ((i >> 1) & 0xff) as u8;
        let b = ((i >> 2) & 0xff) as u8;
        rgbx.extend_from_slice(&[r, g, b, 0x55]);
        rgb.extend_from_slice(&[r, g, b]);
    }

    let rgbx_slice = PixelView::new(
        &rgbx,
        w,
        h,
        (w * 4) as usize,
        &zenpixels::formats::RGBX8_SRGB,
    )
    .unwrap();
    let rgb_slice =
        PixelView::new(&rgb, w, h, (w * 3) as usize, &zenpixels::formats::RGB8_SRGB).unwrap();

    let rgbx_out = JxlEncoderConfig::new()
        .with_fidelity(zencodec::encode::Fidelity::Lossless)
        .job()
        .encoder()
        .unwrap()
        .encode(rgbx_slice)
        .unwrap();
    let rgb_out = JxlEncoderConfig::new()
        .with_fidelity(zencodec::encode::Fidelity::Lossless)
        .job()
        .encoder()
        .unwrap()
        .encode(rgb_slice)
        .unwrap();

    assert_eq!(
        rgbx_out.data(),
        rgb_out.data(),
        "RGBX8 must encode identically to RGB8 (padding byte stripped)"
    );
}

#[cfg(feature = "decode")]
#[test]
fn probe_returns_info() {
    // Encode a minimal image to probe
    #[cfg(feature = "encode")]
    {
        use zencodec::decode::{DecodeJob, DecoderConfig};
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

        let pixels: Vec<rgb::Rgb<u8>> = vec![rgb::Rgb { r: 0, g: 0, b: 0 }; 4];
        let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
            pixels,
            2,
            2,
            zenpixels::PixelFormat::RGB8_SRGB,
        )
        .unwrap();

        let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
        let encoder = config.job().encoder().unwrap();
        let output = encoder.encode(buf.as_view()).unwrap();

        let dec_config = JxlDecoderConfig::new();
        let job = dec_config.job();
        let info = job.probe(output.data()).unwrap();
        assert_eq!(info.width, 2);
        assert_eq!(info.height, 2);
        assert_eq!(info.format, ImageFormat::Jxl);
    }
}

#[cfg(all(feature = "encode", feature = "decode", feature = "zencodec"))]
#[test]
fn metadata_cicp_round_trips_via_enum_color() {
    use zencodec::decode::{DecodeJob, DecoderConfig};
    use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
    use zencodec::{Cicp, Metadata};

    let width = 16u32;
    let height = 16u32;
    let pixels: Vec<rgb::Rgb<u8>> = (0..width * height)
        .map(|i| {
            let v = (i % 256) as u8;
            rgb::Rgb {
                r: v,
                g: 0,
                b: 255 - v,
            }
        })
        .collect();
    let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
        pixels,
        width,
        height,
        zenpixels::PixelFormat::RGB8_SRGB,
    )
    .unwrap();

    // Encode with a Display-P3 CICP in the metadata (no ICC). It must drive
    // the codestream enum color encoding (the JXL CICP fix).
    let meta = Metadata::none().with_cicp(Cicp::DISPLAY_P3);
    let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
    let encoder = config
        .job()
        .with_unfiltered_metadata(zenmeta::metadata::filter(
            &meta,
            &zencodec::MetadataPolicy::PreserveExact,
        ))
        .encoder()
        .unwrap();
    let output = encoder.encode(buf.as_view()).unwrap();

    // The P3 CICP must survive via the codestream enum color.
    let info = JxlDecoderConfig::new().job().probe(output.data()).unwrap();
    assert_eq!(
        info.source_color.cicp,
        Some(Cicp::DISPLAY_P3),
        "Display-P3 CICP should round-trip through the JXL codestream enum color"
    );
}

#[cfg(all(feature = "encode", feature = "decode", feature = "zencodec"))]
#[test]
fn cicp_p3_and_pq_headers_use_relative_intent() {
    use jxl::api::{JxlColorEncoding, JxlColorProfile, JxlDecoder, JxlDecoderOptions};
    use jxl::api::{ProcessingResult, states};
    use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
    use zencodec::{Cicp, Metadata};

    for cicp in [Cicp::DISPLAY_P3, Cicp::new(12, 16, 0, true)] {
        let pixels = vec![rgb::Rgb::new(17u8, 93, 211); 4];
        let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
            pixels,
            2,
            2,
            zenpixels::PixelFormat::RGB8_SRGB,
        )
        .unwrap();
        let encoder = JxlEncoderConfig::new()
            .with_fidelity(zencodec::encode::Fidelity::Lossless)
            .job()
            .with_unfiltered_metadata(zenmeta::metadata::filter(
                &Metadata::none().with_cicp(cicp),
                &zencodec::MetadataPolicy::PreserveExact,
            ))
            .encoder()
            .unwrap();
        let output = encoder.encode(buf.as_view()).unwrap();
        let mut input = output.data();
        let mut decoder = JxlDecoder::<states::Initialized>::new(JxlDecoderOptions::default());
        let header = loop {
            match decoder.process(&mut input).unwrap() {
                ProcessingResult::Complete { result } => break result,
                ProcessingResult::NeedsMoreInput { fallback, .. } => {
                    assert!(!input.is_empty(), "incomplete color header");
                    decoder = fallback;
                }
            }
        };
        let JxlColorProfile::Simple(JxlColorEncoding::RgbColorSpace {
            rendering_intent, ..
        }) = header.embedded_color_profile()
        else {
            panic!("expected RGB enum color encoding");
        };
        assert_eq!(*rendering_intent as u8, 1, "Relative intent for {cicp:?}");
        let decoded = crate::decode(output.data(), None, &[]).unwrap();
        assert_eq!(
            decoded.pixels.into_vec::<u8>().unwrap(),
            [17u8, 93, 211].repeat(4)
        );
    }
}

/// A BT.2100-PQ source re-tags the decode descriptor with PQ transfer +
/// BT.2020 primaries (native HDR signaling) at both probe (`output_info`)
/// and full-decode level. The decoder renders into the signaled encoding,
/// so the descriptor must stop claiming sRGB for HDR streams.
#[cfg(all(feature = "encode", feature = "decode"))]
#[test]
fn decode_descriptor_carries_cicp_pq_hdr() {
    use zencodec::decode::{Decode, DecodeJob, DecoderConfig};
    use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
    use zencodec::{Cicp, Metadata};
    use zenpixels::{Primaries, Transfer};

    let width = 16u32;
    let height = 16u32;
    let pixels: Vec<rgb::Rgb<u8>> = (0..width * height)
        .map(|i| {
            let v = (i % 256) as u8;
            rgb::Rgb { r: v, g: v, b: v }
        })
        .collect();
    let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
        pixels,
        width,
        height,
        zenpixels::PixelFormat::RGB8_SRGB,
    )
    .unwrap();

    let meta = Metadata::none().with_cicp(Cicp::BT2100_PQ_RGB);
    let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
    let encoder = config
        .job()
        .with_unfiltered_metadata(zenmeta::metadata::filter(
            &meta,
            &zencodec::MetadataPolicy::PreserveExact,
        ))
        .encoder()
        .unwrap();
    let output = encoder.encode(buf.as_view()).unwrap();

    // Probe level: output_info's native format carries PQ + BT.2020.
    let oi = JxlDecoderConfig::new()
        .job()
        .output_info(output.data())
        .unwrap();
    assert!(matches!(
        oi.native_format.color(),
        zenpixels::ColorSpace::Rgb {
            transfer: Transfer::Pq,
            primaries: Primaries::Bt2020,
            ..
        }
    ));

    // Full decode: the buffer descriptor carries PQ + BT.2020 (the
    // decoder rendered into the signaled encoding).
    let decoded = JxlDecoderConfig::new()
        .job()
        .decoder(Cow::Borrowed(output.data()), &[])
        .unwrap()
        .decode()
        .unwrap();
    let buf = decoded.into_buffer();
    assert!(matches!(
        buf.format().color(),
        zenpixels::ColorSpace::Rgb {
            transfer: Transfer::Pq,
            primaries: Primaries::Bt2020,
            ..
        }
    ));
}

#[cfg(feature = "decode")]
#[test]
fn streaming_decoder_unsupported() {
    use zencodec::decode::{DecodeJob, DecoderConfig};
    use zencodec::{CodecErrorExt, UnsupportedOperation};

    let dec_config = JxlDecoderConfig::new();
    let job = dec_config.job();
    let result = job.streaming_decoder(Cow::Borrowed(&[0xFF]), &[]);
    match result {
        Err(err) => {
            assert_eq!(
                err.error().unsupported_operation(),
                Some(&UnsupportedOperation::RowLevelDecode)
            );
        }
        Ok(_) => panic!("expected error"),
    }
}

/// Forcing test for the **envelope** error pattern (Pattern B): driving the
/// decoder through `DynDecoderConfig` erases the error to `BoxedError`
/// (`Box<dyn Error + Send + Sync>`), yet a generic consumer still recovers the
/// codec-agnostic [`ErrorCategory`] *and* the originating codec name from the
/// [`CodecError`] envelope. Under Pattern A (`type Error = At<JxlError>`) both
/// recoveries would be `None` after erasure — there would be no `CodecError`
/// to downcast to. This is the whole reason the trait impls return the
/// envelope rather than the typed error.
#[cfg(feature = "decode")]
#[test]
fn dyn_dispatch_preserves_category_and_codec_through_erasure() {
    use zencodec::decode::DynDecoderConfig;
    use zencodec::errors::{CodecError, CodecErrorExt, ErrorCategory, ImageError};

    // Bad JXL magic, long enough to clear any "insufficient data for header"
    // guard: the decoder reads the (invalid) signature and rejects the
    // bitstream as malformed rather than asking for more input.
    let malformed = [0xABu8; 256];

    let dyn_cfg: &dyn DynDecoderConfig = &JxlDecoderConfig::new();
    let erased = dyn_cfg
        .dyn_job()
        .probe(&malformed)
        .expect_err("malformed JXL must fail to probe");

    // The coarse category survives erasure to a plain `Box<dyn Error>`.
    assert_eq!(
        erased.error_category(),
        Some(ErrorCategory::Image(ImageError::Malformed)),
        "bad JXL magic must categorize as Image(Malformed) through dyn dispatch"
    );
    // ...and so does the codec name, so a consumer can tell codecs apart.
    assert_eq!(
        erased.codec_error().and_then(CodecError::codec),
        Some("zenjxl"),
        "the originating codec must be recoverable through dyn dispatch"
    );
}

#[cfg(feature = "encode")]
#[test]
fn capabilities_correct() {
    use zencodec::encode::EncoderConfig;
    let caps = JxlEncoderConfig::capabilities();
    assert!(caps.lossy());
    assert!(caps.lossless());
    assert!(caps.hdr());
    assert!(caps.native_gray());
    assert!(caps.native_alpha());
    assert!(caps.native_16bit(), "native_16bit should be reported");
    assert!(caps.native_f32());
    assert!(
        caps.push_rows(),
        "push_rows should be reported since push_rows/finish are implemented"
    );
    assert!(caps.animation());
    assert!(caps.enforces_max_pixels());
    assert!(caps.enforces_max_memory());
    assert!(caps.stop());
    assert!(caps.gain_map());
    assert_eq!(caps.threads_supported_range(), (1, u16::MAX));
}

#[cfg(feature = "decode")]
#[test]
fn decode_capabilities_correct() {
    use zencodec::decode::DecoderConfig;
    let caps = JxlDecoderConfig::capabilities();
    assert!(caps.icc());
    assert!(caps.cicp());
    assert!(caps.hdr());
    assert!(caps.native_gray());
    assert!(caps.native_16bit());
    assert!(caps.native_f32());
    assert!(caps.native_alpha());
    assert!(caps.animation());
    assert!(caps.cheap_probe());
    assert!(caps.enforces_max_pixels());
    assert!(
        caps.enforces_max_memory(),
        "enforces_max_memory should be reported"
    );
    let expected_max = if cfg!(feature = "threads") {
        u16::MAX
    } else {
        1
    };
    assert_eq!(caps.threads_supported_range(), (1, expected_max));
    assert!(caps.exif());
    assert!(caps.xmp());
    assert!(caps.gain_map());
}

#[cfg(feature = "encode")]
#[test]
fn encode_descriptors_cover_all_layouts() {
    use zencodec::encode::EncoderConfig;
    let descs = JxlEncoderConfig::supported_pixel_formats();
    // Should include RGB, RGBA, BGRA, Gray, GrayAlpha across U8/U16/F32
    assert!(descs.len() >= 13);
}

#[cfg(feature = "decode")]
#[test]
fn decode_descriptors_cover_all_layouts() {
    use zencodec::decode::DecoderConfig;
    let descs = JxlDecoderConfig::supported_pixel_formats();
    // Should include RGB, RGBA, Gray, GrayAlpha across U8/U16/F32
    assert!(descs.len() >= 12);
}

/// Encode with SingleThread threading policy and verify output is valid.
#[cfg(feature = "encode")]
#[test]
fn encode_single_thread() {
    use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
    use zencodec::{ResourceLimits, ThreadingPolicy};

    let width = 16u32;
    let height = 16u32;
    let pixels: Vec<rgb::Rgb<u8>> = (0..width * height)
        .map(|i| {
            let v = (i % 256) as u8;
            rgb::Rgb { r: v, g: v, b: v }
        })
        .collect();
    let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
        pixels,
        width,
        height,
        zenpixels::PixelFormat::RGB8_SRGB,
    )
    .unwrap();

    let limits = ResourceLimits::none().with_threading(ThreadingPolicy::Sequential);
    let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
    let encoder = config.job().with_limits(limits).encoder().unwrap();
    let output = encoder.encode(buf.as_view()).unwrap();

    assert!(!output.data().is_empty());
    assert_eq!(output.format(), ImageFormat::Jxl);
}

/// Roundtrip encode+decode with SingleThread threading policy.
#[cfg(all(feature = "encode", feature = "decode"))]
#[test]
fn roundtrip_single_thread() {
    use zencodec::decode::{Decode, DecodeJob, DecoderConfig};
    use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
    use zencodec::{ResourceLimits, ThreadingPolicy};

    let width = 16u32;
    let height = 16u32;
    let pixels: Vec<rgb::Rgb<u8>> = (0..width * height)
        .map(|i| {
            let v = (i % 256) as u8;
            rgb::Rgb { r: v, g: v, b: v }
        })
        .collect();
    let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
        pixels,
        width,
        height,
        zenpixels::PixelFormat::RGB8_SRGB,
    )
    .unwrap();

    let limits = ResourceLimits::none().with_threading(ThreadingPolicy::Sequential);

    // Encode with single thread
    let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
    let encoder = config.job().with_limits(limits).encoder().unwrap();
    let output = encoder.encode(buf.as_view()).unwrap();
    assert!(!output.data().is_empty());

    // Decode with single thread
    let dec_config = JxlDecoderConfig::new();
    let decoder = dec_config
        .job()
        .with_limits(limits)
        .decoder(Cow::Borrowed(output.data()), &[])
        .unwrap();
    let decoded = decoder.decode().unwrap();
    assert_eq!(decoded.width(), width);
    assert_eq!(decoded.height(), height);
}

/// Verify codec quality round-trips as the original value, not the calibrated one.
#[cfg(feature = "encode")]
#[test]
fn generic_quality_roundtrips() {
    use zencodec::encode::{EncoderConfig, Fidelity};
    for q in [0.0, 10.0, 25.0, 50.0, 75.0, 85.0, 90.0, 95.0, 100.0] {
        let config = JxlEncoderConfig::new().with_fidelity(Fidelity::codec_quality(q));
        assert_eq!(
            config.resolved_target_fidelity(),
            Some(Fidelity::codec_quality(q)),
            "resolved_target_fidelity() should return original value {q}, not calibrated"
        );
    }
}

/// Verify calibrated quality is used internally for distance.
#[cfg(feature = "encode")]
#[test]
fn calibrated_quality_used_for_distance() {
    use zencodec::encode::{EncoderConfig, Fidelity};
    // Generic quality 50 calibrates to ~48.5, which gives distance ~4.15
    let config = JxlEncoderConfig::new().with_fidelity(Fidelity::codec_quality(50.0));
    let calibrated = calibrated_jxl_quality(50.0);
    let expected_distance = quality_to_distance(calibrated);
    let lossy = config.lossy_config().unwrap();
    assert!(
        (lossy.distance() - expected_distance).abs() < 0.01,
        "distance should reflect calibrated quality, not raw generic quality"
    );
    // The calibrated distance should differ from non-calibrated
    let naive_distance = quality_to_distance(50.0);
    assert!(
        (expected_distance - naive_distance).abs() > 0.01,
        "calibration should change the distance (got same value)"
    );
}

/// Verify info() works before render_next_frame is called.
#[cfg(all(feature = "encode", feature = "decode"))]
#[test]
fn animation_frame_decoder_info_before_render() {
    use zencodec::decode::{AnimationFrameDecoder, DecodeJob, DecoderConfig};
    use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

    // Encode a minimal image.
    let width = 4u32;
    let height = 4u32;
    let pixels: Vec<rgb::Rgb<u8>> = vec![
        rgb::Rgb {
            r: 128,
            g: 64,
            b: 32
        };
        16
    ];
    let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
        pixels,
        width,
        height,
        zenpixels::PixelFormat::RGB8_SRGB,
    )
    .unwrap();
    let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
    let encoder = config.job().encoder().unwrap();
    let output = encoder.encode(buf.as_view()).unwrap();

    // Create a full frame decoder but do NOT call render_next_frame yet.
    let dec_config = JxlDecoderConfig::new();
    let ffd = dec_config
        .job()
        .animation_frame_decoder(Cow::Borrowed(output.data()), &[])
        .unwrap();

    // info() should return valid data without panicking.
    let info = ffd.info();
    assert_eq!(info.width, width);
    assert_eq!(info.height, height);
    assert_eq!(info.format, ImageFormat::Jxl);
}

/// H2 (audit): animation decode must gate accumulated retained-frame
/// memory against ResourceLimits.max_memory_bytes.
///
/// We encode a 4-frame animation, then ask the animation decoder to
/// render under a memory cap that's too tight to hold even the first
/// decoded frame. The first call to `render_next_frame` must error.
#[cfg(all(feature = "encode", feature = "decode"))]
#[test]
fn animation_decode_respects_max_memory_bytes() {
    use zencodec::decode::{AnimationFrameDecoder, DecodeJob, DecoderConfig};
    use zencodec::encode::{AnimationFrameEncoder, EncodeJob, EncoderConfig};
    use zencodec::{ResourceLimits, ThreadingPolicy};
    use zenpixels::PixelView;

    // Encode a 4-frame 8x8 RGB animation with lossless to keep deps low.
    let width = 8u32;
    let height = 8u32;
    let stride = (width as usize) * 3;
    let frame_pixels = stride * height as usize;
    let make_frame = |seed: u8| -> Vec<u8> {
        (0..frame_pixels)
            .map(|i| seed.wrapping_add(i as u8))
            .collect()
    };
    let limits_for_encode = ResourceLimits::none().with_threading(ThreadingPolicy::Sequential);
    let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
    let mut enc = config
        .job()
        .with_limits(limits_for_encode)
        .animation_frame_encoder()
        .unwrap();
    for seed in 0u8..4 {
        let frame = make_frame(seed * 17);
        let slice = PixelView::new(
            &frame,
            width,
            height,
            stride,
            &zenpixels::formats::RGB8_SRGB,
        )
        .unwrap();
        enc.push_frame(
            slice,
            zencodec::animation::FrameDuration::from_millis(100),
            None,
        )
        .unwrap();
    }
    let encoded = AnimationFrameEncoder::finish(enc, None).unwrap();

    // Decode with a max_memory_bytes cap below one frame's retained bytes
    // (8 * 8 * 4 = 256 for RGBA8 native output; cap at 128).
    let dec_limits = ResourceLimits::none()
        .with_threading(ThreadingPolicy::Sequential)
        .with_max_memory(128);
    let dec_config = JxlDecoderConfig::new();
    let mut ffd = dec_config
        .job()
        .with_limits(dec_limits)
        .animation_frame_decoder(Cow::Borrowed(encoded.data()), &[])
        .unwrap();

    // First render call triggers decode_all_frames and must fail with
    // a LimitExceeded error from the new accumulated_bytes gate.
    let result = ffd.render_next_frame(None);
    assert!(
        result.is_err(),
        "animation render under tight memory cap must error, got Ok"
    );
}

/// H2 (audit): animation decode must also gate frame count via
/// ResourceLimits.max_frames. Encode 3 frames, cap to 2, expect error.
#[cfg(all(feature = "encode", feature = "decode"))]
#[test]
fn animation_decode_respects_max_frames() {
    use zencodec::decode::{AnimationFrameDecoder, DecodeJob, DecoderConfig};
    use zencodec::encode::{AnimationFrameEncoder, EncodeJob, EncoderConfig};
    use zencodec::{ResourceLimits, ThreadingPolicy};
    use zenpixels::PixelView;

    let width = 4u32;
    let height = 4u32;
    let stride = (width as usize) * 3;
    let frame_pixels = stride * height as usize;
    let make_frame = |seed: u8| -> Vec<u8> {
        (0..frame_pixels)
            .map(|i| seed.wrapping_add(i as u8))
            .collect()
    };
    let enc_limits = ResourceLimits::none().with_threading(ThreadingPolicy::Sequential);
    let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
    let mut enc = config
        .job()
        .with_limits(enc_limits)
        .animation_frame_encoder()
        .unwrap();
    for seed in 0u8..3 {
        let frame = make_frame(seed * 23);
        let slice = PixelView::new(
            &frame,
            width,
            height,
            stride,
            &zenpixels::formats::RGB8_SRGB,
        )
        .unwrap();
        enc.push_frame(
            slice,
            zencodec::animation::FrameDuration::from_millis(50),
            None,
        )
        .unwrap();
    }
    let encoded = AnimationFrameEncoder::finish(enc, None).unwrap();

    let dec_limits = ResourceLimits::none()
        .with_threading(ThreadingPolicy::Sequential)
        .with_max_frames(2);
    let dec_config = JxlDecoderConfig::new();
    let mut ffd = dec_config
        .job()
        .with_limits(dec_limits)
        .animation_frame_decoder(Cow::Borrowed(encoded.data()), &[])
        .unwrap();
    let result = ffd.render_next_frame(None);
    assert!(
        result.is_err(),
        "animation render with 3 frames under max_frames=2 must error"
    );
}

/// Animation EXIF/XMP: the adapter wraps the animation codestream with
/// jxl-encoder's `wrap_in_container`, in libjxl's box order (the
/// codestream header in the first `jxlp` box, then Exif and XMP, then the
/// frames, and no box after them). Assert that order, that the metadata
/// round-trips through a real decode and that every frame still renders,
/// for 8-bit and for 16-bit lossless (which jxl-encoder returns as a
/// level-10 container, which the wrap used to nest whole).
#[cfg(all(feature = "encode", feature = "decode"))]
#[test]
fn animation_exif_xmp_roundtrip() {
    use core::num::NonZeroU64;
    use zencodec::animation::FrameDuration;
    use zencodec::decode::{AnimationFrameDecoder, Decode, DecodeJob, DecoderConfig};
    use zencodec::encode::{AnimationFrameEncoder, EncodeJob, EncoderConfig};
    use zencodec::{ResourceLimits, ThreadingPolicy};
    use zenpixels::{PixelFormat, PixelView};

    /// Top-level box types of a container.
    fn box_types(data: &[u8]) -> Vec<[u8; 4]> {
        let mut out = Vec::new();
        let mut pos = 0;
        while pos + 8 <= data.len() {
            let size = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
            out.push(data[pos + 4..pos + 8].try_into().unwrap());
            pos += if size == 0 { data.len() - pos } else { size };
        }
        out
    }

    let width = 4u32;
    let height = 4u32;
    let exif_data: &[u8] = b"MM\x00\x2a\x00\x00\x00\x08\x00\x02";
    let xmp_data: &[u8] = b"<xmp>anim</xmp>";

    for (descriptor, bytes_per_sample, layout) in [
        (PixelFormat::RGB8_SRGB, 1usize, vec![*b"JXL ", *b"ftyp"]),
        (
            PixelFormat::RGB16_SRGB,
            2,
            vec![*b"JXL ", *b"ftyp", *b"jxll"],
        ),
    ] {
        let stride = (width as usize) * 3 * bytes_per_sample;
        let frame_bytes = stride * height as usize;
        let make_frame = |seed: u8| -> Vec<u8> {
            (0..frame_bytes)
                .map(|i| seed.wrapping_add(i as u8))
                .collect()
        };
        let meta = zencodec::Metadata::none()
            .with_exif(exif_data)
            .with_xmp(xmp_data);

        let enc_limits = ResourceLimits::none().with_threading(ThreadingPolicy::Sequential);
        let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
        let mut enc = config
            .job()
            .with_limits(enc_limits)
            .with_unfiltered_metadata(zenmeta::metadata::filter(
                &meta,
                &zencodec::MetadataPolicy::PreserveExact,
            ))
            .animation_frame_encoder()
            .unwrap();
        for seed in 0u8..2 {
            let frame = make_frame(seed.wrapping_mul(41));
            let slice = PixelView::new(&frame, width, height, stride, &descriptor).unwrap();
            enc.push_frame(
                slice,
                zencodec::animation::FrameDuration::from_millis(50),
                None,
            )
            .unwrap();
        }
        let encoded = AnimationFrameEncoder::finish(enc, None).unwrap();

        // libjxl's box order: the header part, Exif, XMP, then the frames.
        let mut expected = layout;
        expected.extend([*b"jxlp", *b"Exif", *b"xml ", *b"jxlp"]);
        assert_eq!(box_types(encoded.data()), expected, "{descriptor:?}");

        let dec_limits = ResourceLimits::none().with_threading(ThreadingPolicy::Sequential);
        let defaults = JxlDecoderConfig::new();
        let dec_config = if bytes_per_sample == 1 {
            let first = crate::decode::decode(encoded.data(), None, &[]).unwrap();
            assert_eq!(first.info.exif.as_deref(), Some(exif_data));
            assert_eq!(first.info.xmp.as_deref(), Some(xmp_data));
            defaults
        } else {
            let assert_modular_limit = |error: &At<zencodec::CodecError>| {
                assert!(
                    matches!(
                        zencodec::find_cause::<JxlError>(error),
                        Some(JxlError::Decode(jxl::api::Error::LimitExceeded {
                            resource: "modular buffer bits",
                            actual: 32,
                            limit: 16,
                        }))
                    ),
                    "{error:?}"
                );
            };
            for strict in [
                defaults.clone(),
                defaults
                    .clone()
                    .with_max_still_codestream_level(crate::JxlCodestreamLevel::Level10),
            ] {
                let error = strict
                    .job()
                    .animation_frame_decoder(Cow::Borrowed(encoded.data()), &[])
                    .err()
                    .unwrap();
                assert_modular_limit(&error);
            }
            let animation = defaults.with_level10_animation(NonZeroU64::new(2).unwrap());
            let error = animation
                .clone()
                .job()
                .decoder(Cow::Borrowed(encoded.data()), &[])
                .unwrap()
                .decode()
                .unwrap_err();
            assert_modular_limit(&error);
            let error =
                crate::probe_still_with_level(encoded.data(), crate::JxlCodestreamLevel::Level10)
                    .unwrap_err();
            assert!(matches!(
                error.error(),
                JxlError::Decode(jxl::api::Error::LimitExceeded {
                    resource: "modular buffer bits",
                    actual: 32,
                    limit: 16,
                })
            ));
            animation
        };
        let mut ffd = dec_config
            .job()
            .with_limits(dec_limits)
            .animation_frame_decoder(
                Cow::Borrowed(encoded.data()),
                core::slice::from_ref(&descriptor),
            )
            .unwrap();
        for i in 0u8..2 {
            let frame = ffd
                .render_next_frame(None)
                .unwrap()
                .unwrap_or_else(|| panic!("frame {i} should render ({descriptor:?})"));
            assert_eq!(frame.duration(), FrameDuration::from_millis(50));
            let pixels = frame.pixels();
            assert_eq!((pixels.width(), pixels.height()), (width, height));
            assert_eq!(
                pixels.to_contiguous_bytes().unwrap().as_ref(),
                make_frame(i.wrapping_mul(41))
            );
        }
        assert!(ffd.render_next_frame(None).unwrap().is_none());
        assert_eq!(
            ffd.info().embedded_metadata.exif.as_deref(),
            Some(exif_data),
            "EXIF should roundtrip through the animation container wrap"
        );
        assert_eq!(
            ffd.info().embedded_metadata.xmp.as_deref(),
            Some(xmp_data),
            "XMP should roundtrip through the animation container wrap"
        );
    }
}

/// Wave-4 (codec memory plan): the encode memory cap is enforced by
/// jxl-encoder's calibrated pre-flight, not the old `w*h*bpp`
/// input-buffer check. A 256×256 RGB8 input buffer is 196,608 bytes —
/// under a 300,000-byte cap, so the OLD check ADMITTED it — but the
/// core's honest single-threaded peak estimate (tens of bytes per pixel
/// plus fixed overhead) exceeds the cap, so the encode must now be
/// rejected as a zencodec memory-limit error with the core's override
/// hint preserved. Proves the delegation.
#[cfg(feature = "encode")]
#[test]
fn encode_memory_cap_delegates_to_core_estimate() {
    use zencodec::ResourceLimits;
    use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
    use zencodec::errors::{CategorizedError, ErrorCategory, LimitKind, ResourceError};

    let width = 256u32;
    let height = 256u32;
    let pixels: Vec<rgb::Rgb<u8>> = (0..width * height)
        .map(|i| rgb::Rgb {
            r: (i % 256) as u8,
            g: ((i / 3) % 256) as u8,
            b: ((i / 7) % 256) as u8,
        })
        .collect();
    let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
        pixels,
        width,
        height,
        zenpixels::PixelFormat::RGB8_SRGB,
    )
    .unwrap();

    // 300 KB: above the input-buffer bytes (the old check's whole model),
    // far below the honest peak working-set estimate.
    let limits = ResourceLimits::none().with_max_memory(300_000);
    let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
    let encoder = config.job().with_limits(limits).encoder().unwrap();
    let err = encoder
        .encode(buf.as_view())
        .expect_err("tight memory cap must reject via the core's honest pre-flight");

    assert_eq!(
        err.category(),
        ErrorCategory::Resource(ResourceError::Limits(LimitKind::Memory)),
        "core LimitExceeded must surface as the zencodec memory-limit kind, got {err:?}"
    );
    let msg = alloc::format!("{err:?}");
    assert!(
        msg.contains("Limits::with_max_memory_bytes"),
        "the core's raise-the-cap override hint must be preserved, got {msg}"
    );
}

/// The facade forwards memory and allocation preferences independently.
#[cfg(feature = "encode")]
#[test]
fn encode_limits_mapping_forwards_budget_and_alloc_preference() {
    use zencodec::encode::{EncodeJob, EncoderConfig};
    use zencodec::resources::{AllocPreference, ResourceLimits};

    let native_limits = |limits: Option<ResourceLimits>| {
        let mut job = JxlEncoderConfig::new().job();
        if let Some(limits) = limits {
            job = job.with_limits(limits);
        }
        job.encoder()
            .unwrap()
            .into_native_job()
            .unwrap()
            .resource_limits()
    };
    assert!(native_limits(None).is_none());
    let default = native_limits(Some(ResourceLimits::none())).unwrap();
    assert_eq!(default.max_memory_bytes, None);
    assert_eq!(
        default.prefer_fallible_allocations,
        AllocPreference::CodecDefault
    );

    for (allocation, budget) in [
        (AllocPreference::Fallible, None),
        (AllocPreference::CodecDefault, Some(123_456)),
        (AllocPreference::Fallible, Some(7_000_000)),
        (AllocPreference::Infallible, None),
    ] {
        let mut limits = ResourceLimits::none().with_prefer_fallible_allocations(allocation);
        if let Some(budget) = budget {
            limits = limits.with_max_memory(budget);
        }
        let attached = native_limits(Some(limits)).unwrap();
        assert_eq!(attached.prefer_fallible_allocations, allocation);
        assert_eq!(attached.max_memory_bytes, budget);
    }
}

/// A moderate explicit budget admits a normal encode: the core's
/// pre-flight accepts (walking threads down internally if needed — the
/// thread choice is the core's tested behaviour, not asserted here) and
/// the encode completes. Guards the delegation against over-rejection.
#[cfg(feature = "encode")]
#[test]
fn encode_moderate_memory_budget_succeeds() {
    use zencodec::ResourceLimits;
    use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

    let width = 128u32;
    let height = 128u32;
    let pixels: Vec<rgb::Rgb<u8>> = (0..width * height)
        .map(|i| rgb::Rgb {
            r: (i % 256) as u8,
            g: ((i / 5) % 256) as u8,
            b: ((i / 11) % 256) as u8,
        })
        .collect();
    let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
        pixels,
        width,
        height,
        zenpixels::PixelFormat::RGB8_SRGB,
    )
    .unwrap();

    // 1 GiB comfortably covers the honest 128×128 estimate.
    let limits = ResourceLimits::none().with_max_memory(1024 * 1024 * 1024);
    let config = JxlEncoderConfig::new()
        .with_fidelity(zencodec::encode::Fidelity::Lossless)
        .with_generic_effort(1);
    let encoder = config.job().with_limits(limits).encoder().unwrap();
    let output = encoder
        .encode(buf.as_view())
        .expect("moderate budget must admit a normal encode");
    assert!(!output.data().is_empty());
    assert_eq!(output.format(), ImageFormat::Jxl);
}

/// Wave-4: the ANIMATION encode path forwards the memory budget too.
/// Two 256×256 RGB frames accumulate 393,216 input bytes — under a
/// 500,000-byte cap, so the adapter's own input-accumulation gate in
/// `push_frame` admits them — but the core's honest per-frame estimate
/// exceeds the cap, so `finish()` must reject (previously the animation
/// path forwarded NO limits at all and encoded happily under any cap).
#[cfg(feature = "encode")]
#[test]
fn animation_encode_memory_cap_delegates_to_core() {
    use zencodec::ResourceLimits;
    use zencodec::encode::{AnimationFrameEncoder, EncodeJob, EncoderConfig};
    use zencodec::errors::{CategorizedError, ErrorCategory, LimitKind, ResourceError};
    use zenpixels::PixelView;

    let width = 256u32;
    let height = 256u32;
    let stride = (width as usize) * 3;
    let frame_bytes = stride * height as usize;
    let make_frame = |seed: u8| -> Vec<u8> {
        (0..frame_bytes)
            .map(|i| seed.wrapping_add(i as u8))
            .collect()
    };

    let limits = ResourceLimits::none().with_max_memory(500_000);
    let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
    let mut enc = config
        .job()
        .with_limits(limits)
        .animation_frame_encoder()
        .unwrap();
    for seed in 0u8..2 {
        let frame = make_frame(seed * 31);
        let slice = PixelView::new(
            &frame,
            width,
            height,
            stride,
            &zenpixels::formats::RGB8_SRGB,
        )
        .unwrap();
        enc.push_frame(
            slice,
            zencodec::animation::FrameDuration::from_millis(100),
            None,
        )
        .expect("accumulated input bytes are under the cap — push_frame must admit");
    }
    let err = AnimationFrameEncoder::finish(enc, None)
        .expect_err("animation finish under a tight cap must reject via the core pre-flight");

    assert_eq!(
        err.category(),
        ErrorCategory::Resource(ResourceError::Limits(LimitKind::Memory)),
        "animation core LimitExceeded must surface as the memory-limit kind, got {err:?}"
    );
    let msg = alloc::format!("{err:?}");
    assert!(
        msg.contains("Limits::with_max_memory_bytes"),
        "the core's override hint must be preserved on the animation path, got {msg}"
    );
}

/// Encode with gain map via zencodec trait → decode → verify gain map roundtrips.
#[cfg(all(feature = "encode", feature = "decode"))]
#[test]
fn gain_map_roundtrip_via_trait() {
    use crate::GainMapBundle;
    use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

    // Build a small base image.
    let width = 8u32;
    let height = 8u32;
    let pixels: Vec<rgb::Rgb<u8>> = (0..width * height)
        .map(|i| {
            let v = (i % 256) as u8;
            rgb::Rgb { r: v, g: v, b: v }
        })
        .collect();
    let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
        pixels,
        width,
        height,
        zenpixels::PixelFormat::RGB8_SRGB,
    )
    .unwrap();

    // Build a fake gain map bundle.
    // The gain map codestream doesn't need to be valid JXL for this test —
    // the decoder just stores the raw bytes without parsing them.
    let fake_metadata = vec![0x01, 0x02, 0x03, 0x04];
    let fake_gain_map_codestream = vec![0xFF, 0x0A, 0xDE, 0xAD, 0xBE, 0xEF];
    let bundle = GainMapBundle {
        metadata: fake_metadata.clone(),
        color_encoding: None,
        alt_icc_compressed: None,
        gain_map_codestream: fake_gain_map_codestream.clone(),
    };
    let jhgm_payload = bundle.serialize();

    // Encode with gain map attached.
    let config = JxlEncoderConfig::new()
        .with_fidelity(zencodec::encode::Fidelity::Lossless)
        .with_gain_map(jhgm_payload);
    let encoder = config.job().encoder().unwrap();
    let output = encoder.encode(buf.as_view()).unwrap();

    // The output should be in container format (not bare codestream).
    assert!(
        jxl_encoder::is_container(output.data()),
        "output with gain map should be in container format"
    );

    // Decode with jxl-rs and verify gain map roundtripped.
    let decode_result = crate::decode::decode(output.data(), None, &[]).unwrap();
    let decoded_gm = decode_result
        .gain_map
        .expect("decoded output should contain a gain map");
    assert_eq!(
        decoded_gm.metadata, fake_metadata,
        "gain map metadata should roundtrip"
    );
    assert_eq!(
        decoded_gm.gain_map_codestream, fake_gain_map_codestream,
        "gain map codestream should roundtrip"
    );
    assert!(
        decoded_gm.color_encoding.is_none(),
        "color_encoding should be None"
    );
    assert!(
        decoded_gm.alt_icc_compressed.is_none(),
        "alt_icc should be None"
    );
}

/// Encode with gain map via native encode API → decode → verify gain map roundtrips.
#[cfg(all(feature = "encode", feature = "decode"))]
#[test]
fn gain_map_roundtrip_native() {
    use crate::GainMapBundle;
    use imgref::Img;

    // Build a small base image.
    let width = 8u32;
    let height = 8u32;
    let pixels: Vec<rgb::Rgb<u8>> = (0..width * height)
        .map(|i| {
            let v = (i % 256) as u8;
            rgb::Rgb { r: v, g: v, b: v }
        })
        .collect();
    let img = Img::new(pixels, width as usize, height as usize);

    // Encode losslessly (produces bare codestream).
    let config = jxl_encoder::LosslessConfig::default();
    let encoded = jxl_encoder::convenience::encode_rgb8_lossless(img.as_ref(), &config).unwrap();

    // Build a gain map bundle and append it.
    let bundle = GainMapBundle {
        metadata: vec![0xAA, 0xBB],
        // Structured linear RGB from the libjxl v0.13.0 gain-map golden.
        color_encoding: Some(vec![0x50, 0xB4, 0x00]),
        alt_icc_compressed: None,
        gain_map_codestream: vec![0xFF, 0x0A, 0x01, 0x02],
    };
    let with_gm = jxl_encoder::append_gain_map_box(&encoded, &bundle.serialize()).unwrap();

    // Should now be container format.
    assert!(jxl_encoder::is_container(&with_gm));

    // Decode and verify gain map.
    let decode_result = crate::decode::decode(&with_gm, None, &[]).unwrap();
    let decoded_gm = decode_result
        .gain_map
        .expect("decoded output should contain a gain map");
    assert_eq!(decoded_gm.metadata, vec![0xAA, 0xBB]);
    assert_eq!(decoded_gm.color_encoding, Some(vec![0x50, 0xB4, 0x00]));
    assert!(decoded_gm.alt_icc_compressed.is_none());
    assert_eq!(decoded_gm.gain_map_codestream, vec![0xFF, 0x0A, 0x01, 0x02]);

    let malformed = GainMapBundle {
        color_encoding: Some(vec![0xCC, 0xDD]),
        ..bundle
    };
    let with_gm = jxl_encoder::append_gain_map_box(&encoded, &malformed.serialize()).unwrap();
    let error = crate::decode::decode(&with_gm, None, &[]).unwrap_err();
    assert!(matches!(
        error.error(),
        JxlError::Decode(jxl::api::Error::InvalidEnum(46, field)) if field == "ColorSpace"
    ));
}

/// Encoding without gain map should not produce container format.
#[cfg(feature = "encode")]
#[test]
fn no_gain_map_stays_bare_codestream() {
    use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

    let width = 4u32;
    let height = 4u32;
    let pixels: Vec<rgb::Rgb<u8>> = vec![rgb::Rgb { r: 0, g: 0, b: 0 }; 16];
    let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
        pixels,
        width,
        height,
        zenpixels::PixelFormat::RGB8_SRGB,
    )
    .unwrap();

    // No gain map, no metadata → bare codestream.
    let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
    let encoder = config.job().encoder().unwrap();
    let output = encoder.encode(buf.as_view()).unwrap();

    assert!(
        !jxl_encoder::is_container(output.data()),
        "output without gain map should be a bare codestream"
    );
}

/// GainMapBundle serialize→parse roundtrip (independent of encode/decode).
#[cfg(feature = "decode")]
#[test]
fn gain_map_bundle_serialize_parse_roundtrip() {
    use crate::GainMapBundle;

    // Alternate ICC from native 33a8f828, tests/testdata/gain-map/want_icc.jhgm.
    // Field SHA-256: 7b8b9dfd46781cad1d4200bfae5908e398c8622faef0d14102c4e5be43cabd4c.
    const ALT_ICC: [u8; 228] = [
        0x07, 0x06, 0x09, 0x07, 0xc8, 0xe4, 0x86, 0x7b, 0x15, 0xf3, 0x58, 0x35, 0x2c, 0xb4, 0x88,
        0x2b, 0x42, 0x89, 0x65, 0x5e, 0x2b, 0x52, 0x14, 0x7e, 0xf5, 0xb1, 0xac, 0x81, 0xe1, 0x5d,
        0x61, 0xf1, 0xf7, 0x02, 0x7f, 0xae, 0xd5, 0xe7, 0xfa, 0x73, 0x7d, 0x3d, 0xd7, 0xe8, 0xdb,
        0x59, 0x38, 0x1a, 0x8d, 0x3e, 0x9d, 0x8f, 0x10, 0x35, 0x78, 0xd8, 0x05, 0x02, 0x00, 0x00,
        0xef, 0x8e, 0x0d, 0x1d, 0x00, 0x12, 0x00, 0x00, 0x00, 0x70, 0x00, 0x00, 0x02, 0x56, 0xdb,
        0x75, 0xf2, 0x79, 0x98, 0x59, 0xad, 0xe5, 0xa7, 0x68, 0xac, 0xf5, 0xaa, 0x1a, 0xc8, 0x5e,
        0x20, 0x00, 0x00, 0x00, 0x64, 0x4c, 0x9a, 0x31, 0x30, 0xa4, 0x4c, 0x05, 0x00, 0x00, 0x70,
        0x0c, 0xe3, 0x66, 0xb2, 0xc6, 0xe7, 0x48, 0x39, 0x22, 0xe4, 0x0b, 0xb1, 0x76, 0x6b, 0xbe,
        0x4c, 0x91, 0x72, 0xe4, 0x8b, 0x94, 0x32, 0x6c, 0xbe, 0x4c, 0x91, 0x72, 0x00, 0x29, 0x53,
        0x01, 0x1c, 0xc3, 0xb8, 0x99, 0x3c, 0x7d, 0xce, 0x90, 0x61, 0x21, 0xd4, 0x5e, 0xab, 0x03,
        0x9d, 0x6e, 0x73, 0x86, 0x01, 0x78, 0xb5, 0xdb, 0x7f, 0xff, 0x9d, 0x6f, 0xe2, 0x5d, 0x09,
        0xed, 0x17, 0xd2, 0x7f, 0xff, 0xdd, 0x57, 0xd4, 0x7f, 0xff, 0xed, 0x57, 0xc4, 0xdd, 0x2d,
        0x05, 0x36, 0x90, 0x31, 0x69, 0xc6, 0xc0, 0x70, 0xa6, 0x0e, 0x79, 0xfb, 0x61, 0x71, 0xeb,
        0xdc, 0x85, 0x10, 0xb1, 0x16, 0x7a, 0xeb, 0x81, 0x8f, 0xdd, 0xb2, 0xa4, 0x22, 0xe6, 0x2d,
        0x50, 0x5b, 0xad, 0x6e, 0x5c, 0x31, 0x63, 0x52, 0x79, 0x4f, 0x4c, 0x93, 0xf1, 0xa7, 0x50,
        0x46, 0xd9, 0x00,
    ];

    let bundle = GainMapBundle {
        metadata: vec![0x10, 0x20, 0x30],
        color_encoding: Some(vec![0x02]),
        alt_icc_compressed: Some(ALT_ICC.to_vec()),
        gain_map_codestream: vec![0xFF, 0x0A, 0x00, 0x01],
    };

    let serialized = bundle.serialize();
    let parsed = GainMapBundle::parse(&serialized).unwrap();
    assert_eq!(bundle, parsed);

    let mut malformed = GainMapBundle {
        color_encoding: Some(vec![0xAA, 0xBB]),
        alt_icc_compressed: Some(vec![0xCC; 64]),
        ..bundle
    };
    let error = GainMapBundle::parse(&malformed.serialize()).unwrap_err();
    assert!(matches!(
        error.error(),
        jxl::api::Error::InvalidEnum(12, field) if field == "ColorSpace"
    ));

    malformed.color_encoding = Some(vec![0x02]);
    let error = GainMapBundle::parse(&malformed.serialize()).unwrap_err();
    assert!(
        matches!(error.error(), jxl::api::Error::Lz77Disallowed),
        "{error:?}"
    );
}

// ── EXIF / XMP metadata roundtrip tests ────────────────────────────

/// Encode with EXIF → decode → verify EXIF bytes roundtrip through JxlInfo.
#[cfg(all(feature = "encode", feature = "decode"))]
#[test]
fn exif_roundtrip() {
    use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

    let width = 8u32;
    let height = 8u32;
    let pixels: Vec<rgb::Rgb<u8>> = vec![rgb::Rgb { r: 0, g: 0, b: 0 }; 64];
    let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
        pixels,
        width,
        height,
        zenpixels::PixelFormat::RGB8_SRGB,
    )
    .unwrap();

    // Minimal EXIF blob (starts with byte order marker, just enough to be recognizable)
    let exif_data: &[u8] = b"MM\x00\x2a\x00\x00\x00\x08\x00\x00";
    let meta = zencodec::Metadata::none().with_exif(exif_data);

    let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
    let encoder = config
        .job()
        .with_unfiltered_metadata(zenmeta::metadata::filter(
            &meta,
            &zencodec::MetadataPolicy::PreserveExact,
        ))
        .encoder()
        .unwrap();
    let output = encoder.encode(buf.as_view()).unwrap();

    // Output must be container format (EXIF is stored in a container box).
    assert!(
        jxl_encoder::is_container(output.data()),
        "output with EXIF should be in container format"
    );

    // Decode and verify EXIF roundtripped.
    let result = crate::decode::decode(output.data(), None, &[]).unwrap();
    let decoded_exif = result
        .info
        .exif
        .expect("decoded output should contain EXIF");
    assert_eq!(
        decoded_exif, exif_data,
        "EXIF data should roundtrip exactly"
    );
}

/// Encode with XMP → decode → verify XMP bytes roundtrip through JxlInfo.
#[cfg(all(feature = "encode", feature = "decode"))]
#[test]
fn xmp_roundtrip() {
    use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

    let width = 8u32;
    let height = 8u32;
    let pixels: Vec<rgb::Rgb<u8>> = vec![rgb::Rgb { r: 0, g: 0, b: 0 }; 64];
    let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
        pixels,
        width,
        height,
        zenpixels::PixelFormat::RGB8_SRGB,
    )
    .unwrap();

    let xmp_data: &[u8] = b"<?xml version=\"1.0\"?><x:xmpmeta xmlns:x=\"adobe:ns:meta/\"/>";
    let meta = zencodec::Metadata::none().with_xmp(xmp_data);

    let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
    let encoder = config
        .job()
        .with_unfiltered_metadata(zenmeta::metadata::filter(
            &meta,
            &zencodec::MetadataPolicy::PreserveExact,
        ))
        .encoder()
        .unwrap();
    let output = encoder.encode(buf.as_view()).unwrap();

    assert!(
        jxl_encoder::is_container(output.data()),
        "output with XMP should be in container format"
    );

    let result = crate::decode::decode(output.data(), None, &[]).unwrap();
    let decoded_xmp = result.info.xmp.expect("decoded output should contain XMP");
    assert_eq!(
        decoded_xmp.as_slice(),
        xmp_data,
        "XMP data should roundtrip exactly"
    );
}

/// Encode with both EXIF and XMP → decode → verify both roundtrip.
#[cfg(all(feature = "encode", feature = "decode"))]
#[test]
fn exif_and_xmp_roundtrip() {
    use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

    let width = 4u32;
    let height = 4u32;
    let pixels: Vec<rgb::Rgb<u8>> = vec![rgb::Rgb { r: 0, g: 0, b: 0 }; 16];
    let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
        pixels,
        width,
        height,
        zenpixels::PixelFormat::RGB8_SRGB,
    )
    .unwrap();

    let exif_data: &[u8] = b"MM\x00\x2a\x00\x00\x00\x08\x00\x01";
    let xmp_data: &[u8] = b"<xmp>test</xmp>";
    let meta = zencodec::Metadata::none()
        .with_exif(exif_data)
        .with_xmp(xmp_data);

    let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
    let encoder = config
        .job()
        .with_unfiltered_metadata(zenmeta::metadata::filter(
            &meta,
            &zencodec::MetadataPolicy::PreserveExact,
        ))
        .encoder()
        .unwrap();
    let output = encoder.encode(buf.as_view()).unwrap();

    let result = crate::decode::decode(output.data(), None, &[]).unwrap();
    assert_eq!(
        result.info.exif.as_deref(),
        Some(exif_data),
        "EXIF should roundtrip"
    );
    assert_eq!(
        result.info.xmp.as_deref(),
        Some(xmp_data),
        "XMP should roundtrip"
    );
}

/// Bare codestream (no container) should return None for EXIF/XMP.
#[cfg(all(feature = "encode", feature = "decode"))]
#[test]
fn bare_codestream_no_metadata() {
    use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

    let width = 4u32;
    let height = 4u32;
    let pixels: Vec<rgb::Rgb<u8>> = vec![rgb::Rgb { r: 0, g: 0, b: 0 }; 16];
    let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
        pixels,
        width,
        height,
        zenpixels::PixelFormat::RGB8_SRGB,
    )
    .unwrap();

    // No metadata → bare codestream.
    let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
    let encoder = config.job().encoder().unwrap();
    let output = encoder.encode(buf.as_view()).unwrap();

    // Confirm it's a bare codestream.
    assert!(!jxl_encoder::is_container(output.data()));

    let result = crate::decode::decode(output.data(), None, &[]).unwrap();
    assert!(
        result.info.exif.is_none(),
        "bare codestream should have no EXIF"
    );
    assert!(
        result.info.xmp.is_none(),
        "bare codestream should have no XMP"
    );
}

/// ICC profile roundtrip (encode with structured sRGB → decode → verify ICC present).
#[cfg(all(feature = "encode", feature = "decode"))]
#[test]
fn icc_from_structured_color() {
    use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

    let width = 4u32;
    let height = 4u32;
    let pixels: Vec<rgb::Rgb<u8>> = vec![rgb::Rgb { r: 0, g: 0, b: 0 }; 16];
    let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
        pixels,
        width,
        height,
        zenpixels::PixelFormat::RGB8_SRGB,
    )
    .unwrap();

    let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
    let encoder = config.job().encoder().unwrap();
    let output = encoder.encode(buf.as_view()).unwrap();

    let result = crate::decode::decode(output.data(), None, &[]).unwrap();
    // JXL with structured sRGB color should synthesize an ICC profile.
    assert!(
        result.info.icc_profile.is_some(),
        "sRGB image should have a synthesized ICC profile"
    );
}

/// EXIF/XMP wired through zencodec ImageInfo in the trait-based decode path.
#[cfg(all(feature = "encode", feature = "decode"))]
#[test]
fn exif_xmp_in_image_info() {
    use zencodec::decode::{Decode, DecodeJob, DecoderConfig};
    use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

    let width = 8u32;
    let height = 8u32;
    let pixels: Vec<rgb::Rgb<u8>> = vec![rgb::Rgb { r: 0, g: 0, b: 0 }; 64];
    let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
        pixels,
        width,
        height,
        zenpixels::PixelFormat::RGB8_SRGB,
    )
    .unwrap();

    let exif_data: &[u8] = b"MM\x00\x2a\x00\x00\x00\x08\x00\x00";
    let xmp_data: &[u8] = b"<xmp>hi</xmp>";
    let meta = zencodec::Metadata::none()
        .with_exif(exif_data)
        .with_xmp(xmp_data);

    let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
    let encoder = config
        .job()
        .with_unfiltered_metadata(zenmeta::metadata::filter(
            &meta,
            &zencodec::MetadataPolicy::PreserveExact,
        ))
        .encoder()
        .unwrap();
    let output = encoder.encode(buf.as_view()).unwrap();

    // Decode via zencodec trait path.
    let dec_config = JxlDecoderConfig::new();
    let decoder = dec_config
        .job()
        .decoder(Cow::Borrowed(output.data()), &[])
        .unwrap();
    let decoded = decoder.decode().unwrap();
    let info = decoded.info();
    assert_eq!(
        info.embedded_metadata.exif.as_deref(),
        Some(exif_data),
        "EXIF should be accessible via ImageInfo"
    );
    assert_eq!(
        info.embedded_metadata.xmp.as_deref(),
        Some(xmp_data),
        "XMP should be accessible via ImageInfo"
    );
}

/// The `AllocPreference` override must not change decoded bytes: `Fallible`,
/// `Infallible`, and the default (`CodecDefault`) decode of the same JXL
/// produce byte-identical output. Only the allocation *strategy* differs.
#[cfg(all(feature = "encode", feature = "decode"))]
#[test]
fn fallible_alloc_decode_matches_default() {
    use zencodec::decode::{Decode, DecodeJob, DecoderConfig};
    use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
    use zencodec::resources::{AllocPreference, ResourceLimits};

    // Lossless RGBA8 so the decoded bytes are deterministic.
    let width = 48u32;
    let height = 40u32;
    let pixels: Vec<rgb::Rgba<u8>> = (0..width * height)
        .map(|i| rgb::Rgba {
            r: (i % 256) as u8,
            g: ((i / 3) % 256) as u8,
            b: ((i / 7) % 256) as u8,
            a: 255,
        })
        .collect();
    let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgba<u8>>(
        pixels,
        width,
        height,
        zenpixels::PixelFormat::RGBA8_SRGB,
    )
    .unwrap();

    let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
    let encoder = config.job().encoder().unwrap();
    let encoded = encoder.encode(buf.as_view()).unwrap();

    let decode_with = |pref: Option<AllocPreference>| -> Vec<u8> {
        let dec_config = JxlDecoderConfig::new();
        let mut job = dec_config.job();
        if let Some(p) = pref {
            job = job.with_limits(ResourceLimits::none().with_prefer_fallible_allocations(p));
        }
        let decoder = job.decoder(Cow::Borrowed(encoded.data()), &[]).unwrap();
        let decoded = decoder.decode().unwrap();
        decoded.pixels().to_contiguous_bytes().unwrap().into_owned()
    };

    let default_bytes = decode_with(None);
    let codec_default_bytes = decode_with(Some(AllocPreference::CodecDefault));
    let fallible_bytes = decode_with(Some(AllocPreference::Fallible));
    let infallible_bytes = decode_with(Some(AllocPreference::Infallible));

    assert!(!default_bytes.is_empty());
    assert_eq!(
        default_bytes, codec_default_bytes,
        "CodecDefault must match no-limits default"
    );
    assert_eq!(
        default_bytes, fallible_bytes,
        "Fallible must match default bytes"
    );
    assert_eq!(
        default_bytes, infallible_bytes,
        "Infallible must match default bytes"
    );
}

/// `estimate_decode_resources` reports a non-trivial peak (output buffer +
/// working set + overhead), a serial threading model, and a peak that
/// grows with image area.
#[cfg(feature = "decode")]
#[test]
fn estimate_decode_resources_is_sane() {
    use zencodec::decode::DecoderConfig;
    use zencodec::estimate::{ComputeEnvironment, ImageCharacteristics};

    let cfg = JxlDecoderConfig::new();
    let compute = ComputeEnvironment::conservative();
    let small = ImageCharacteristics::new(256, 256, zenpixels::PixelFormat::RGBA8_SRGB);
    let large = ImageCharacteristics::new(2048, 2048, zenpixels::PixelFormat::RGBA8_SRGB);

    let es = cfg.estimate_decode_resources(&small, &compute);
    let el = cfg.estimate_decode_resources(&large, &compute);

    // Peak must exceed the bare output buffer (W*H*4) — there is a working
    // set + fixed overhead on top.
    let small_output = 256u64 * 256 * 4;
    assert!(
        es.peak_memory_bytes_est().unwrap() > small_output,
        "peak must exceed the bare output buffer"
    );
    // Larger image → larger peak and at-least-as-large wall time.
    assert!(
        el.peak_memory_bytes_est().unwrap() > es.peak_memory_bytes_est().unwrap(),
        "peak must grow with area"
    );
    assert!(el.wall_ms().unwrap() >= es.wall_ms().unwrap());
}

#[cfg(feature = "decode")]
#[test]
fn estimate_decode_resources_includes_reference_frame_bound() {
    use zencodec::decode::DecoderConfig;
    use zencodec::estimate::{ComputeEnvironment, ImageCharacteristics};

    let cfg = JxlDecoderConfig::new();
    let compute = ComputeEnvironment::conservative();

    for (w, h, fmt) in [
        (256u32, 256u32, zenpixels::PixelFormat::RGB8_SRGB),
        (1024, 768, zenpixels::PixelFormat::RGBA8_SRGB),
        (512, 512, zenpixels::PixelFormat::RGBAF32_LINEAR),
    ] {
        let img = ImageCharacteristics::new(w, h, fmt);
        let est = cfg.estimate_decode_resources(&img, &compute);
        let pixels = u64::from(w) * u64::from(h);
        let peak_est = est.peak_memory_bytes_est().expect("est modeled");
        let peak_max = est.peak_memory_bytes_max().expect("max modeled");
        assert_eq!(peak_max, peak_est + pixels * 64);
    }

    // Extreme dimensions saturate cleanly at u64::MAX without panicking.
    let huge =
        ImageCharacteristics::new(u32::MAX, u32::MAX, zenpixels::PixelFormat::RGBAF32_LINEAR);
    let huge_est = cfg.estimate_decode_resources(&huge, &compute);
    assert_eq!(huge_est.peak_memory_bytes_est(), Some(u64::MAX));
    assert_eq!(huge_est.peak_memory_bytes_max(), Some(u64::MAX));
}

#[cfg(feature = "reconstruct-hdr")]
#[test]
fn exp2_f32_matches_exact_and_fractional_stops() {
    for (stops, expected) in [
        (0.0f32, 1.0f32),
        (1.0, 2.0),
        (2.0, 4.0),
        (3.0, 8.0),
        (-1.0, 0.5),
        (-2.0, 0.25),
    ] {
        assert_eq!(decoding::exp2_f32(stops), expected, "integer stop {stops}");
    }
    for stops in [-3.25f32, -0.5, 0.25, 0.5, 1.5, 2.32, 4.75] {
        let got = decoding::exp2_f32(stops);
        let want = 2.0f32.powf(stops);
        let rel = (got - want).abs() / want.max(1e-30);
        assert!(
            rel < 1e-6,
            "stops={stops}: got={got}, want={want}, rel={rel}"
        );
    }
    assert_eq!(decoding::exp2_f32(f32::INFINITY), f32::INFINITY);
    assert_eq!(decoding::exp2_f32(f32::NEG_INFINITY), 0.0);
}

#[cfg(feature = "encode")]
#[test]
fn row_encoder_strided_rgbx8_and_bgrx8_dirty_padding_match_rgb8() {
    use zencodec::encode::{
        EncodeDeclaration, EncodeJob as _, EncoderConfig as _, RowEncoder as _,
    };
    use zenpixels::{PixelFormat, PixelView};

    // Cover 1px, small odd, SIMD-tail, and >64-row multi-strip heights.
    for &(w, h) in &[(1u32, 1u32), (3, 2), (17, 5), (33, 70)] {
        let wu = w as usize;
        let hu = h as usize;
        let stride3 = wu * 3 + 7;
        let stride4 = (wu + 3) * 4 + 3;

        let mut rgb = vec![0xA1u8; stride3 * hu];
        let mut rgbx = vec![0xB2u8; stride4 * hu];
        let mut bgrx = vec![0xC3u8; stride4 * hu];
        for y in 0..hu {
            for x in 0..wu {
                let r = ((x * 19 + y * 13 + 5) & 0xFF) as u8;
                let g = ((x * 11 + y * 29 + 7) & 0xFF) as u8;
                let b = ((x * 37 + y * 17 + 3) & 0xFF) as u8;
                let dirty_x = ((x ^ y).wrapping_mul(41) & 0xFE) as u8;

                let o3 = y * stride3 + x * 3;
                rgb[o3..o3 + 3].copy_from_slice(&[r, g, b]);

                let o4 = y * stride4 + x * 4;
                rgbx[o4..o4 + 4].copy_from_slice(&[r, g, b, dirty_x]);
                bgrx[o4..o4 + 4].copy_from_slice(&[b, g, r, dirty_x ^ 0x5A]);
            }
        }

        let encode_rows = |buf: &[u8], stride: usize, fmt: PixelFormat| {
            let decl = EncodeDeclaration::new(w, h, fmt.clone());
            let mut enc = JxlEncoderConfig::new().job().row_encoder(&decl).unwrap();
            let view = PixelView::new(buf, w, h, stride, fmt).unwrap();
            enc.push_rows(view).unwrap();
            enc.finish().unwrap().into_vec()
        };

        let out_rgb = encode_rows(&rgb, stride3, PixelFormat::RGB8_SRGB);
        let out_rgbx = encode_rows(&rgbx, stride4, PixelFormat::RGBX8_SRGB);
        let out_bgrx = encode_rows(&bgrx, stride4, PixelFormat::BGRX8_SRGB);
        assert_eq!(out_rgbx, out_rgb, "strided row RGBX8 != RGB8 ({w}x{h})");
        assert_eq!(out_bgrx, out_rgb, "strided row BGRX8 != RGB8 ({w}x{h})");
    }
}
