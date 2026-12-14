//! What a JXL encode says about its pixels when the caller's metadata says
//! nothing, and what an Exif box holds.

#![cfg(all(feature = "encode", feature = "decode", feature = "zencodec"))]

use std::borrow::Cow;

use zencodec::decode::{Decode, DecodeJob, DecoderConfig};
use zencodec::encode::{EncodeJob, Encoder, EncoderConfig, Fidelity};
use zencodec::{Metadata, MetadataPolicy};
use zenjxl::{JxlDecoderConfig, JxlEncoderConfig};
use zenpixels::{PixelFormat, PixelView};

fn encode(desc: PixelFormat, meta: Option<Metadata>) -> Vec<u8> {
    let (w, h) = (8u32, 4u32);
    let bpp = desc.layout().bytes_per_pixel();
    let bytes: Vec<u8> = (0..w as usize * h as usize * bpp)
        .map(|i| (i * 37) as u8)
        .collect();
    let slice = PixelView::new(&bytes, w, h, w as usize * bpp, &desc).unwrap();
    let mut job = JxlEncoderConfig::new()
        .with_fidelity(Fidelity::codec_quality(90.0))
        .job();
    if let Some(m) = meta {
        job = job.with_unfiltered_metadata(zenmeta::metadata::filter(
            &m,
            &MetadataPolicy::PreserveExact,
        ));
    }
    job.encoder().unwrap().encode(slice).unwrap().into_vec()
}

fn decode(bytes: &[u8]) -> zencodec::decode::DecodeOutput {
    JxlDecoderConfig::new()
        .job()
        .decoder(Cow::Borrowed(bytes), &[])
        .unwrap()
        .decode()
        .unwrap()
}

/// PQ and HLG pixels with no colour metadata were tagged sRGB.
#[test]
fn hdr_and_wide_gamut_descriptors_are_signalled_without_metadata() {
    for (desc, primaries, transfer) in [
        (PixelFormat::RGB16_BT2100_PQ, 9, 16),
        (PixelFormat::RGB16_BT2100_HLG_SCENE, 9, 18),
        (
            PixelFormat::RGB8_SRGB
                .with_primaries(zenpixels::Primaries::DisplayP3)
                .unwrap(),
            12,
            13,
        ),
    ] {
        let out = decode(&encode(desc.clone(), None));
        let cicp = out
            .info()
            .source_color
            .cicp
            .unwrap_or_else(|| panic!("{desc:?}: no colour signalled"));
        assert_eq!(
            (cicp.color_primaries, cicp.transfer_characteristics),
            (primaries, transfer),
            "{desc:?}"
        );
    }
}

/// A JPEG-style `Exif\0\0` prefix doesn't reach the Exif box.
#[test]
fn a_jpeg_exif_prefix_is_not_boxed() {
    let tiff = {
        let mut e = zenmeta::exif::Exif::new(zenmeta::exif::TextEncoding::Ascii);
        e.set_copyright("(c) test");
        e.to_bytes()
    };
    let mut app1 = b"Exif\0\0".to_vec();
    app1.extend_from_slice(&tiff);
    let out = decode(&encode(
        PixelFormat::RGB8_SRGB,
        Some(Metadata::none().with_exif(app1)),
    ));
    let exif = out.metadata().exif.expect("EXIF kept");
    assert_eq!(&exif[..], &tiff[..], "the box holds the TIFF stream");
}

/// Regression test for #29: lossless encode of Display P3 (and BT.2100 PQ/HLG)
/// must advertise exact native descriptors so negotiators do not gamut-convert
/// to sRGB, and must round-trip code values bit-identically with P3 CICP.
#[test]
fn lossless_display_p3_and_hdr_descriptors_are_advertised_and_bit_exact() {
    let supported = JxlEncoderConfig::supported_pixel_formats();
    let p3_rgb8 = PixelFormat::RGB8_SRGB
        .with_primaries(zenpixels::Primaries::DisplayP3)
        .unwrap();
    let p3_rgba8 = PixelFormat::RGBA8_SRGB
        .with_primaries(zenpixels::Primaries::DisplayP3)
        .unwrap();
    let p3_rgb16 = PixelFormat::RGB16_SRGB
        .with_primaries(zenpixels::Primaries::DisplayP3)
        .unwrap();
    let p3_rgbf32 = PixelFormat::RGBF32_LINEAR
        .with_primaries(zenpixels::Primaries::DisplayP3)
        .unwrap();

    for desc in [
        &p3_rgb8,
        &p3_rgba8,
        &p3_rgb16,
        &p3_rgbf32,
        &PixelFormat::RGB16_BT2100_PQ,
        &PixelFormat::RGB16_BT2100_HLG_SCENE,
    ] {
        assert!(
            supported.contains(desc),
            "JxlEncoderConfig::supported_pixel_formats() missing {desc:?}"
        );
        let negotiated = zenpixels_convert::Negotiate::select(
            desc,
            supported,
            &zenpixels_convert::ConvertPolicy::default(),
        )
        .expect("negotiator must match native JXL descriptor");
        assert_eq!(
            negotiated.format(),
            desc,
            "negotiator must select {desc:?} verbatim without gamut conversion"
        );
    }

    // Saturated Display P3 primaries (outside sRGB gamut) must round-trip
    // bit-identically under lossless encode with CICP (12, 13, 0, true).
    let (w, h) = (4u32, 4u32);
    let mut rgb8 = Vec::with_capacity((w * h * 3) as usize);
    for i in 0..(w * h) {
        let px = match i % 4 {
            0 => [255u8, 0, 0],
            1 => [0, 255, 0],
            2 => [0, 0, 255],
            _ => [240, 128, 32],
        };
        rgb8.extend_from_slice(&px);
    }
    let view = PixelView::new(&rgb8, w, h, (w * 3) as usize, &p3_rgb8).unwrap();
    let encoded = JxlEncoderConfig::new()
        .with_fidelity(Fidelity::Lossless)
        .job()
        .encoder()
        .unwrap()
        .encode(view)
        .unwrap()
        .into_vec();

    let decoded = decode(&encoded);
    let cicp = decoded
        .info()
        .source_color
        .cicp
        .expect("Display P3 CICP must be signalled");
    assert_eq!(
        (
            cicp.color_primaries,
            cicp.transfer_characteristics,
            cicp.matrix_coefficients,
            cicp.full_range,
        ),
        (12, 13, 0, true)
    );
    let got_bytes = decoded.pixels().to_contiguous_bytes().unwrap();
    assert_eq!(
        &got_bytes[..],
        &rgb8[..],
        "lossless Display P3 RGB8 pixels must round-trip bit-identically"
    );
}
