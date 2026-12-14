//! Regression tests for #21: `probe()` and `JxlDecodeJob::probe()` surface
//! leading and trailing EXIF/XMP container boxes (including `brob`) without
//! decoding pixels.

#![cfg(all(feature = "encode", feature = "decode", feature = "zencodec"))]

use std::borrow::Cow;

use zencodec::decode::{Decode, DecodeJob, DecodePolicy, DecoderConfig};
use zencodec::encode::{EncodeJob, Encoder, EncoderConfig, Fidelity};
use zencodec::{Metadata, MetadataPolicy};
use zenjxl::{JxlDecoderConfig, JxlEncoderConfig};
use zenpixels::PixelView;

const JXL_SIG_AND_FTYP: &[u8] = &[
    // Signature box: 12 bytes
    0, 0, 0, 12, b'J', b'X', b'L', b' ', 0x0D, 0x0A, 0x87, 0x0A,
    // ftyp box: 20 bytes ("jxl ", minor 0, compat "jxl ")
    0, 0, 0, 20, b'f', b't', b'y', b'p', b'j', b'x', b'l', b' ', 0, 0, 0, 0, b'j', b'x', b'l', b' ',
];

fn box_bytes(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let total = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    out
}

fn exif_box(tiff: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(4 + tiff.len());
    payload.extend_from_slice(&0u32.to_be_bytes());
    payload.extend_from_slice(tiff);
    box_bytes(b"Exif", &payload)
}

fn xmp_box(xml: &[u8]) -> Vec<u8> {
    box_bytes(b"xml ", xml)
}

/// Encode `raw` as a minimal valid RFC 7932 Brotli stream containing a single
/// uncompressed meta-block (`raw.len() <= 65535` and `>= 1`).
fn brotli_uncompressed(raw: &[u8]) -> Vec<u8> {
    assert!(!raw.is_empty() && raw.len() <= 65535);
    let mlen_minus_1 = (raw.len() - 1) as u32;
    // Bitstream LSB-first:
    // - WBITS=16 -> `0` (1 bit)
    // - ISLAST=0 -> `0` (1 bit)
    // - MNIBBLES=4 -> `00` (2 bits)
    // - MLEN-1 -> 16 bits
    // - ISUNCOMPRESSED=1 -> `1` (1 bit)
    // - 3 zero padding bits to next byte boundary (total = 24 bits = 3 bytes)
    let hdr_bits: u32 = (mlen_minus_1 << 4) | (1u32 << 20);
    let mut out = Vec::with_capacity(3 + raw.len() + 1);
    out.push((hdr_bits & 0xFF) as u8);
    out.push(((hdr_bits >> 8) & 0xFF) as u8);
    out.push(((hdr_bits >> 16) & 0xFF) as u8);
    out.extend_from_slice(raw);
    // Final empty last meta-block: ISLAST=1, ISLASTEMPTY=1 -> 0b11
    out.push(0x03);
    out
}

fn brob_box(inner_type: &[u8; 4], inner_payload: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(4 + inner_payload.len() + 8);
    payload.extend_from_slice(inner_type);
    payload.extend_from_slice(&brotli_uncompressed(inner_payload));
    box_bytes(b"brob", &payload)
}

fn tiny_bare_codestream() -> Vec<u8> {
    let pixels = vec![128u8; 8 * 8 * 3];
    let view = PixelView::new(&pixels, 8, 8, 8 * 3, &zenpixels::formats::RGB8_SRGB).unwrap();
    let encoded = JxlEncoderConfig::new()
        .with_fidelity(Fidelity::Lossless)
        .job()
        .encoder()
        .unwrap()
        .encode(view)
        .unwrap()
        .into_vec();
    assert!(
        encoded.starts_with(&[0xFF, 0x0A]),
        "expected bare codestream when no metadata is attached"
    );
    encoded
}

fn sample_tiff(tag: &str) -> Vec<u8> {
    let mut e = zenmeta::exif::Exif::new(zenmeta::exif::TextEncoding::Ascii);
    e.set_copyright(tag);
    e.to_bytes()
}

#[test]
fn probe_bare_codestream_has_no_exif_or_xmp() {
    let bare = tiny_bare_codestream();
    let info = zenjxl::probe(&bare).unwrap();
    assert!(info.exif.is_none());
    assert!(info.xmp.is_none());
}

#[test]
fn probe_returns_leading_exif_and_xmp_and_honors_policy() {
    let codestream = tiny_bare_codestream();
    let tiff = sample_tiff("leading-exif");
    let xmp = b"<x:xmpmeta>leading</x:xmpmeta>".to_vec();

    let mut container = JXL_SIG_AND_FTYP.to_vec();
    container.extend_from_slice(&exif_box(&tiff));
    container.extend_from_slice(&xmp_box(&xmp));
    container.extend_from_slice(&box_bytes(b"jxlc", &codestream));

    let probed = zenjxl::probe(&container).unwrap();
    assert_eq!(probed.exif.as_deref(), Some(tiff.as_slice()));
    assert_eq!(probed.xmp.as_deref(), Some(xmp.as_slice()));

    let job_info = JxlDecoderConfig::new().job().probe(&container).unwrap();
    assert_eq!(
        job_info.embedded_metadata.exif.as_deref(),
        Some(tiff.as_slice())
    );
    assert_eq!(
        job_info.embedded_metadata.xmp.as_deref(),
        Some(xmp.as_slice())
    );

    // Policy filtering still strips metadata when requested.
    let stripped = JxlDecoderConfig::new()
        .job()
        .try_with_policy(
            DecodePolicy::none()
                .with_allow_exif(false)
                .with_allow_xmp(false),
        )
        .unwrap()
        .probe(&container)
        .unwrap();
    assert!(stripped.embedded_metadata.exif.is_none());
    assert!(stripped.embedded_metadata.xmp.is_none());
}

#[test]
fn probe_returns_trailing_exif_and_xmp_matching_decode() {
    let tiff = sample_tiff("trailing-exif");
    let xmp = b"<x:xmpmeta>trailing</x:xmpmeta>".to_vec();

    let pixels = vec![42u8; 8 * 8 * 3];
    let view = PixelView::new(&pixels, 8, 8, 8 * 3, &zenpixels::formats::RGB8_SRGB).unwrap();
    let meta = Metadata::none()
        .with_exif(tiff.clone())
        .with_xmp(xmp.clone());
    let encoded = JxlEncoderConfig::new()
        .with_fidelity(Fidelity::Lossless)
        .job()
        .with_unfiltered_metadata(zenmeta::metadata::filter(
            &meta,
            &MetadataPolicy::PreserveExact,
        ))
        .encoder()
        .unwrap()
        .encode(view)
        .unwrap()
        .into_vec();

    let probed = zenjxl::probe(&encoded).unwrap();
    let decoded = JxlDecoderConfig::new()
        .job()
        .decoder(Cow::Borrowed(&encoded), &[])
        .unwrap()
        .decode()
        .unwrap();

    assert_eq!(probed.exif.as_deref(), Some(tiff.as_slice()));
    assert_eq!(probed.xmp.as_deref(), Some(xmp.as_slice()));
    assert_eq!(
        probed.exif.as_deref(),
        decoded.metadata().exif.as_deref(),
        "probe EXIF must match decode EXIF"
    );
    assert_eq!(
        probed.xmp.as_deref(),
        decoded.metadata().xmp.as_deref(),
        "probe XMP must match decode XMP"
    );
}

#[test]
fn probe_last_box_wins_across_leading_and_trailing_boxes() {
    let codestream = tiny_bare_codestream();
    let tiff_first = sample_tiff("first-exif");
    let tiff_last = sample_tiff("last-exif");
    let xmp_first = b"<x:xmpmeta>first</x:xmpmeta>".to_vec();
    let xmp_last = b"<x:xmpmeta>last</x:xmpmeta>".to_vec();

    let mut container = JXL_SIG_AND_FTYP.to_vec();
    container.extend_from_slice(&exif_box(&tiff_first));
    container.extend_from_slice(&xmp_box(&xmp_first));
    container.extend_from_slice(&box_bytes(b"jxlc", &codestream));
    container.extend_from_slice(&exif_box(&tiff_last));
    container.extend_from_slice(&xmp_box(&xmp_last));

    let probed = zenjxl::probe(&container).unwrap();
    let decoded = zenjxl::decode(&container, None, &[]).unwrap();
    assert_eq!(probed.exif.as_deref(), Some(tiff_last.as_slice()));
    assert_eq!(probed.xmp.as_deref(), Some(xmp_last.as_slice()));
    assert_eq!(probed.exif, decoded.info.exif);
    assert_eq!(probed.xmp, decoded.info.xmp);
}

#[test]
fn probe_returns_leading_and_trailing_brob_exif_and_xmp() {
    let codestream = tiny_bare_codestream();
    let tiff_lead = sample_tiff("brob-leading-exif");
    let xmp_lead = b"<x:xmpmeta>brob-leading</x:xmpmeta>".to_vec();
    let tiff_trail = sample_tiff("brob-trailing-exif");
    let xmp_trail = b"<x:xmpmeta>brob-trailing</x:xmpmeta>".to_vec();

    let mut exif_lead_inner = 0u32.to_be_bytes().to_vec();
    exif_lead_inner.extend_from_slice(&tiff_lead);
    let mut exif_trail_inner = 0u32.to_be_bytes().to_vec();
    exif_trail_inner.extend_from_slice(&tiff_trail);

    // 1. Leading brob boxes before jxlc
    let mut leading_container = JXL_SIG_AND_FTYP.to_vec();
    leading_container.extend_from_slice(&brob_box(b"Exif", &exif_lead_inner));
    leading_container.extend_from_slice(&brob_box(b"xml ", &xmp_lead));
    leading_container.extend_from_slice(&box_bytes(b"jxlc", &codestream));

    let probed_lead = zenjxl::probe(&leading_container).unwrap();
    let decoded_lead = zenjxl::decode(&leading_container, None, &[]).unwrap();
    assert_eq!(probed_lead.exif.as_deref(), Some(tiff_lead.as_slice()));
    assert_eq!(probed_lead.xmp.as_deref(), Some(xmp_lead.as_slice()));
    assert_eq!(probed_lead.exif, decoded_lead.info.exif);
    assert_eq!(probed_lead.xmp, decoded_lead.info.xmp);

    // 2. Trailing brob boxes after jxlc
    let mut trailing_container = JXL_SIG_AND_FTYP.to_vec();
    trailing_container.extend_from_slice(&box_bytes(b"jxlc", &codestream));
    trailing_container.extend_from_slice(&brob_box(b"Exif", &exif_trail_inner));
    trailing_container.extend_from_slice(&brob_box(b"xml ", &xmp_trail));

    let probed_trail = zenjxl::probe(&trailing_container).unwrap();
    let decoded_trail = zenjxl::decode(&trailing_container, None, &[]).unwrap();
    assert_eq!(probed_trail.exif.as_deref(), Some(tiff_trail.as_slice()));
    assert_eq!(probed_trail.xmp.as_deref(), Some(xmp_trail.as_slice()));
    assert_eq!(probed_trail.exif, decoded_trail.info.exif);
    assert_eq!(probed_trail.xmp, decoded_trail.info.xmp);
}

#[test]
fn probe_ignores_truncated_trailing_box_without_failing_header() {
    let codestream = tiny_bare_codestream();
    let tiff = sample_tiff("valid-leading");

    let mut container = JXL_SIG_AND_FTYP.to_vec();
    container.extend_from_slice(&exif_box(&tiff));
    container.extend_from_slice(&box_bytes(b"jxlc", &codestream));
    // Append truncated trailing box header claiming 9999 bytes
    container.extend_from_slice(&9999u32.to_be_bytes());
    container.extend_from_slice(b"xml ");
    container.extend_from_slice(b"partial");

    let probed = zenjxl::probe(&container).unwrap();
    assert_eq!(probed.width, 8);
    assert_eq!(probed.height, 8);
    assert_eq!(probed.exif.as_deref(), Some(tiff.as_slice()));
    assert!(probed.xmp.is_none());
}
