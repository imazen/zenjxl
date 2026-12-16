extern crate std;

use super::*;

#[test]
fn probe_box_walk_keeps_legacy_end_of_file_framing() {
    let mut data = b"\0\0\0\x0cJXL \r\n\x87\n".to_vec();
    data.extend_from_slice(&1u32.to_be_bytes());
    data.extend_from_slice(b"xml ");
    data.extend_from_slice(&19u64.to_be_bytes());
    data.extend_from_slice(b"xmp");
    let prefix = data.len();

    for (short_size, long_size, expected) in [(0u32, None, 3usize), (1, Some(0u64), 2)] {
        data.truncate(prefix);
        data.extend_from_slice(&short_size.to_be_bytes());
        data.extend_from_slice(b"hCdR");
        if let Some(size) = long_size {
            data.extend_from_slice(&size.to_be_bytes());
        }
        data.extend_from_slice(&[0x03, 0xe8, 0x01, 0x90]);
        let boxes: Vec<_> = probe_boxes(&data).collect();
        assert_eq!(boxes.len(), expected);
        assert_eq!(boxes[1].kind(), *b"xml ");
        assert_eq!(boxes[1].payload(), b"xmp");
        if short_size == 0 {
            assert_eq!(boxes[2].kind(), *b"hCdR");
            assert_eq!(boxes[2].payload(), &[0x03, 0xe8, 0x01, 0x90]);
        }
    }
}

#[test]
fn native_bounded_still_preserves_both_geometry_error_axes() {
    use zencodec::errors::LimitKind;

    // Bare headers with default metadata, one long axis and no frame payload.
    let wide = [
        0xff, 0x0a, 0x1e, 0x00, 0x00, 0x00, 0xf0, 0xff, 0xff, 0x03, 0x30,
    ];
    let tall = [
        0xff, 0x0a, 0xfe, 0xff, 0x7f, 0x00, 0xf0, 0x00, 0x00, 0x00, 0x30,
    ];
    for (header, expected_kind, expected_text) in [
        (
            &wide[..],
            LimitKind::Width,
            "width 1048576 exceeds limit 262144",
        ),
        (
            &tall[..],
            LimitKind::Height,
            "height 1048576 exceeds limit 262144",
        ),
    ] {
        let error = probe_still_with_level(header, JxlCodestreamLevel::Level10).unwrap_err();
        assert!(matches!(
            error.error(),
            JxlError::LimitExceeded(text, kind)
                if *kind == expected_kind && text == expected_text
        ));
        assert!(matches!(
            probe_still_with_level(header, JxlCodestreamLevel::Level5)
                .unwrap_err()
                .error(),
            JxlError::Decode(jxl::api::Error::ImageDimensionTooLarge(1_048_576))
        ));
    }
}

#[cfg(feature = "zencodec")]
#[test]
fn level10_animation_intersects_native_header_cap_including_zero() {
    let rule = HeaderAdmission {
        mode: CodestreamAdmission::Animation(NonZeroU64::new(7)),
        limits: None,
        orientation: OrientationHint::Correct,
    };
    for (native, expected) in [(None, 7), (Some(9), 7), (Some(6), 6), (Some(0), 0)] {
        let mut options = JxlDecoderOptions::default();
        options.limits_mut().set_max_frame_headers(native);
        rule.configure(&mut options, 0).unwrap();
        assert_eq!(options.limits().max_frame_headers(), Some(expected));
        assert_eq!(
            options.limits().max_codestream_level(),
            JxlCodestreamLevel::Level10
        );
    }
}

#[cfg(feature = "zencodec")]
#[test]
fn level10_still_fallback_keeps_native_zero_header_ceiling() {
    let data = read_jxl_test_file("with_preview.jxl");
    let mut input = data.as_slice();
    let rule = HeaderAdmission {
        mode: CodestreamAdmission::Animation(NonZeroU64::new(2)),
        limits: None,
        orientation: OrientationHint::Correct,
    };
    let decoder = read_header(
        &mut input,
        || {
            JxlDecoderOptions::default()
                .with_limits(jxl::api::JxlDecoderLimits::default().with_max_frame_headers(0))
        },
        Some(rule),
    )
    .unwrap();
    assert!(decoder.basic_info().animation.is_none());
    let error = decoder.process(&mut input).err().unwrap();
    assert!(matches!(
        error.error(),
        jxl::api::Error::LimitExceeded {
            resource: "frame_headers",
            actual: 1,
            limit: 0,
        }
    ));
}

#[test]
fn level10_header_checks_keep_level5_canvas_and_preview_axes() {
    use zencodec::errors::LimitKind;

    let mut bytes: &[u8] = include_bytes!("../../tests/fixtures/orientation5_transpose.jxl");
    let decoder = read_native_header(&mut bytes, JxlDecoderOptions::default()).unwrap();
    let mut info = decoder.basic_info().clone();
    let rule = HeaderAdmission {
        mode: CodestreamAdmission::Still(JxlCodestreamLevel::Level10),
        limits: None,
        orientation: OrientationHint::Preserve,
    };
    rule.check_geometry(&info).unwrap();

    info.preview_size = Some(((1 << 18) + 1, 1));
    assert!(matches!(
        rule.check_geometry(&info).unwrap_err().error(),
        JxlError::LimitExceeded(_, LimitKind::Width)
    ));

    info.preview_size = None;
    info.coded_size = (1, (1 << 18) + 1);
    assert!(matches!(
        rule.check_geometry(&info).unwrap_err().error(),
        JxlError::LimitExceeded(_, LimitKind::Height)
    ));
}

#[test]
fn rgb_output_keeps_nonstandard_white_point() {
    let color = output_rgb_space(
        Some((&JxlPrimaries::P3, &JxlWhitePoint::E)),
        Transfer::Linear,
        AlphaMode::Straight,
    );
    let primaries = color.custom_primaries().expect("explicit chromaticities");
    assert_eq!(
        primaries.white_point().xy(),
        JxlWhitePoint::E.to_xy_coords()
    );
    let (r, g, b) = primaries.chromaticity();
    assert_eq!([r, g, b], JxlPrimaries::P3.to_xy_coords());
    assert_eq!(color.transfer(), Some(Transfer::Linear));
    assert_eq!(color.alpha(), AlphaMode::Straight);
}

/// Helper: read a test file from the zenjxl-decoder resource directory.
fn read_jxl_test_file(name: &str) -> Vec<u8> {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../zenjxl-decoder/zenjxl-decoder/resources/test")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| {
        panic!("failed to read test file {}: {}", path.display(), e);
    })
}

#[test]
fn extra_channel_alpha_from_rgba_image() {
    // 3x3a has an alpha channel
    let data = read_jxl_test_file("3x3a_srgb_lossless.jxl");
    let info = probe(&data).unwrap();

    assert!(info.has_alpha);
    assert_eq!(info.extra_channels.len(), 1);

    let alpha = &info.extra_channels[0];
    assert_eq!(alpha.channel_type, JxlExtraChannelType::Alpha);
    assert!(alpha.bits_per_sample > 0);
    assert_eq!(alpha.dim_shift, 0); // full resolution alpha
}

#[test]
fn extra_channel_enumeration_multi_channel() {
    let data = read_jxl_test_file("extra_channels.jxl");
    let info = probe(&data).unwrap();

    // This file should have extra channels
    assert!(
        !info.extra_channels.is_empty(),
        "extra_channels.jxl should have extra channels"
    );

    // Verify all channels have valid metadata
    for ec in &info.extra_channels {
        assert!(ec.bits_per_sample > 0 && ec.bits_per_sample <= 32);
        assert!(ec.dim_shift <= 3);
    }
}

#[test]
fn no_extra_channels_for_rgb_image() {
    let data = read_jxl_test_file("3x3_srgb_lossless.jxl");
    let info = probe(&data).unwrap();

    // RGB-only image: no alpha, no extra channels
    assert!(!info.has_alpha);
    assert!(
        info.extra_channels.is_empty(),
        "RGB image should have no extra channels"
    );
}

#[test]
fn channel_type_mapping_covers_known_types() {
    // Verify the mapping function handles all ExtraChannel variants without panic
    let variants = [
        ExtraChannel::Alpha,
        ExtraChannel::Depth,
        ExtraChannel::SpotColor,
        ExtraChannel::SelectionMask,
        ExtraChannel::Black,
        ExtraChannel::CFA,
        ExtraChannel::Thermal,
        ExtraChannel::Optional,
        ExtraChannel::Unknown,
        ExtraChannel::Reserved0,
        ExtraChannel::Reserved1,
        ExtraChannel::Reserved2,
        ExtraChannel::Reserved3,
        ExtraChannel::Reserved4,
        ExtraChannel::Reserved5,
        ExtraChannel::Reserved6,
        ExtraChannel::Reserved7,
    ];

    for variant in &variants {
        let mapped = JxlExtraChannelType::from_jxl(variant);
        // Just verify it doesn't panic and returns something sensible
        match variant {
            ExtraChannel::Alpha => assert_eq!(mapped, JxlExtraChannelType::Alpha),
            ExtraChannel::Depth => assert_eq!(mapped, JxlExtraChannelType::Depth),
            ExtraChannel::SpotColor => assert_eq!(mapped, JxlExtraChannelType::SpotColor),
            ExtraChannel::SelectionMask => {
                assert_eq!(mapped, JxlExtraChannelType::SelectionMask)
            }
            ExtraChannel::Black => assert_eq!(mapped, JxlExtraChannelType::Black),
            ExtraChannel::CFA => assert_eq!(mapped, JxlExtraChannelType::Cfa),
            ExtraChannel::Thermal => assert_eq!(mapped, JxlExtraChannelType::Thermal),
            ExtraChannel::Optional => assert_eq!(mapped, JxlExtraChannelType::Optional),
            _ => {
                // Reserved and Unknown map to Unknown(n)
                assert!(
                    matches!(mapped, JxlExtraChannelType::Unknown(_)),
                    "expected Unknown for {variant:?}, got {mapped:?}"
                );
            }
        }
    }
}

#[test]
fn preview_detected_when_present() {
    let data = read_jxl_test_file("with_preview.jxl");
    let info = probe(&data).unwrap();

    let (pw, ph) = info
        .preview_size
        .expect("expected preview_size for with_preview.jxl");
    assert!(pw > 0 && ph > 0, "preview dimensions should be positive");
}

#[test]
fn no_preview_for_regular_image() {
    let data = read_jxl_test_file("basic.jxl");
    let info = probe(&data).unwrap();

    assert!(
        info.preview_size.is_none(),
        "basic.jxl should not have a preview"
    );
}

#[test]
fn extra_channels_survive_full_decode() {
    // Verify extra_channels are also populated after full decode, not just probe
    let data = read_jxl_test_file("3x3a_srgb_lossless.jxl");
    let output = decode(&data, None, &[]).unwrap();

    assert_eq!(output.info.extra_channels.len(), 1);
    assert_eq!(
        output.info.extra_channels[0].channel_type,
        JxlExtraChannelType::Alpha
    );
}

#[test]
fn preview_size_survives_full_decode() {
    let data = read_jxl_test_file("with_preview.jxl");
    let output = decode(&data, None, &[]).unwrap();

    let (pw, ph) = output
        .info
        .preview_size
        .expect("preview_size should be set after full decode");
    assert!(pw > 0 && ph > 0);
}

// ── Audit H1/H3/H4 regression tests ────────────────────────────────

/// H1: max_memory_bytes must reach the decoder.
///
/// A pathologically tight memory cap (one byte) forwarded into
/// jxl-rs's `options.limits.max_memory_bytes` should make the decoder
/// abort, not silently allocate. Before the fix the field was dropped
/// at the wrapper -> decoder hop.
#[test]
fn max_memory_bytes_propagates_to_decoder() {
    let data = read_jxl_test_file("3x3_srgb_lossless.jxl");
    let limits = JxlLimits {
        max_pixels: None,
        // 1 byte: well below anything jxl-rs can allocate during decode.
        max_memory_bytes: Some(1),
    };
    let result = decode(&data, Some(&limits), &[]);
    assert!(
        result.is_err(),
        "expected decode to fail under a 1-byte memory cap, got Ok"
    );
}

/// H1: a generous max_memory_bytes does not break the happy path.
#[test]
fn generous_max_memory_bytes_decodes_ok() {
    let data = read_jxl_test_file("3x3_srgb_lossless.jxl");
    let limits = JxlLimits {
        max_pixels: None,
        max_memory_bytes: Some(64 * 1024 * 1024),
    };
    let result = decode(&data, Some(&limits), &[]);
    assert!(result.is_ok(), "decode under 64 MB cap should succeed");
}

/// H3: header dimensions exceeding `u32::MAX` are flagged as malformed,
/// not silently truncated.
#[test]
fn dim_to_u32_rejects_oversized_dimension() {
    // On 32-bit targets `usize == u32` and this can't overflow; skip.
    if usize::BITS <= 32 {
        return;
    }
    let too_big: usize = (u32::MAX as usize) + 1;
    let err = dim_to_u32(too_big, "width").expect_err("must reject");
    assert!(matches!(err, JxlError::MalformedImage(_)));
}

/// H3: dimensions that fit pass through unchanged.
#[test]
fn dim_to_u32_accepts_normal_dimensions() {
    assert_eq!(dim_to_u32(0, "w").unwrap(), 0);
    assert_eq!(dim_to_u32(1, "w").unwrap(), 1);
    assert_eq!(dim_to_u32(4096, "w").unwrap(), 4096);
    assert_eq!(dim_to_u32(u32::MAX as usize, "w").unwrap(), u32::MAX);
}

/// H4: the buffer-size product overflowing usize must surface as
/// `OutOfMemory` (a size overflow, not a configured `LimitExceeded` cap),
/// not wrap and produce an undersized allocation.
#[test]
fn checked_buf_size_rejects_overflow() {
    // Pick a width and height whose product overflows usize on both
    // 32- and 64-bit. usize::MAX as both factors guarantees that.
    let res = checked_buf_size(usize::MAX, 2, 1, 1);
    assert!(matches!(res, Err(JxlError::OutOfMemory(_))));

    // Overflow further down the multiplication chain.
    let res = checked_buf_size(usize::MAX / 4 + 1, 1, 4, 1);
    assert!(matches!(res, Err(JxlError::OutOfMemory(_))));
}

/// H4: small dimensions compute the expected sizes.
#[test]
fn checked_buf_size_happy_path() {
    let (row, total) = checked_buf_size(640, 480, 4, 1).unwrap();
    assert_eq!(row, 640 * 4);
    assert_eq!(total, 640 * 4 * 480);

    let (row, total) = checked_buf_size(1, 1, 1, 1).unwrap();
    assert_eq!(row, 1);
    assert_eq!(total, 1);
}
