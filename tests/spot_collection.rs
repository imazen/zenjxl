//! Exercise the public collection API from native encode to mapped coverage
//! across RGB, grayscale, and CMYK inputs with spot and alpha channels.
#![cfg(all(feature = "collections", feature = "encode"))]

use std::path::PathBuf;

use jxl_encoder::{ImageMetadata, LosslessConfig, PixelLayout, api::ExtraChannel};
use zencodec::{
    CodecSet, ImageFormat, SharedPulse,
    collection::{Composition, ImageRequest, OpenRequest},
    image::{AuxiliaryKind, ColorContribution, ImageOutput, MappedImage, Meaning, Row},
    operation::{ImageSummary, PolicySet},
    source::{ReadAtShim, SliceReadAt},
};
use zenjxl::{JxlCodestreamLevel, collection::JxlCollectionConfig, probe_still_with_level};
use zenpixels::{AlphaMode, ChannelOrder, ColorSpace, PixelFormat, SampleType};

const INK: [f32; 4] = [0.25, 0.5, 0.75, 0.5];
const MASK: [u8; 6] = [255, 0, 255, 0, 255, 0];
const ALPHA: [u8; 6] = [204, 102, 255, 51, 153, 255];
const VIEWS: [(Composition, ColorContribution); 2] = [
    (Composition::Uncomposited, ColorContribution::Separate),
    (Composition::Composited, ColorContribution::Applied),
];

fn u8_to_f32(v: u8) -> f32 {
    f32::from(v) * (1.0 / 255.0)
}

fn decoder_cmyk_icc() -> Vec<u8> {
    let base = std::env::var_os("ZENJXL_DECODER_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../zenjxl-decoder"));
    let path = base
        .join("zenjxl-decoder")
        .join("resources/test/conformance_test_images/cmyk_layers.jxl");
    let cmyk_jxl =
        std::fs::read(&path).unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    let icc = probe_still_with_level(&cmyk_jxl, JxlCodestreamLevel::Level10)
        .expect("probe cmyk_layers.jxl at Level 10")
        .icc_profile
        .expect("cmyk_layers.jxl carries an embedded CMYK ICC profile");
    assert_eq!(&icc[16..20], b"CMYK");
    icc
}

fn open_first(
    bytes: &[u8],
    view: Composition,
    state: ColorContribution,
) -> (ImageOutput, PixelFormat) {
    let codecs = CodecSet::new().with_collection(JxlCollectionConfig::new(4, 16));
    let mut input = ReadAtShim(SliceReadAt::new(bytes));
    let mut opened = codecs
        .open_collection(
            ImageFormat::Jxl,
            &mut input,
            OpenRequest::new(view, 8),
            PolicySet::new(),
            SharedPulse::default(),
        )
        .unwrap();
    let image = opened
        .first_image(&ImageRequest::new())
        .unwrap()
        .unwrap()
        .into_output();
    assert_eq!(
        ImageSummary::new(&image).applied_spot_colors,
        usize::from(state == ColorContribution::Applied)
    );
    let format = image
        .with_pixels(|p| {
            assert_eq!(p.format().layout().sample(), SampleType::F32);
            p.format().clone()
        })
        .unwrap();
    (image, format)
}

fn plane_row_f32(mapped: &dyn MappedImage, index: usize, y: usize) -> Vec<f32> {
    let plane = mapped.plane(index).unwrap().unwrap();
    let Row::Bytes(bytes) = plane.samples.row(y).unwrap() else {
        panic!("expected F32 row bytes");
    };
    bytemuck::cast_slice(bytes).to_vec()
}

fn assert_aux_plane(
    mapped: &dyn MappedImage,
    index: usize,
    expected_kind: &AuxiliaryKind,
    expected_samples: &[u8; 6],
) {
    let plane = mapped.plane(index).unwrap().unwrap();
    let Meaning::Auxiliary(aux) = plane.meaning else {
        panic!("expected auxiliary plane at {index}");
    };
    assert_eq!(&aux.kind, expected_kind);
    if let (
        AuxiliaryKind::SpotColor { linear_rgba: a, .. },
        AuxiliaryKind::SpotColor { linear_rgba: b, .. },
    ) = (&aux.kind, expected_kind)
    {
        assert_eq!(a.map(f32::to_bits), b.map(f32::to_bits));
    }
    for y in 0..2 {
        let vals = plane_row_f32(mapped, index, y);
        assert_eq!(vals.len(), 3);
        for x in 0..3 {
            assert_eq!(vals[x], u8_to_f32(expected_samples[y * 3 + x]));
        }
    }
}

#[test]
fn separate_and_composited_outputs_preserve_the_same_ink() {
    let extras = [ExtraChannel::spot_color(&MASK, INK)];
    let bytes = LosslessConfig::new()
        .with_effort(3)
        .encode_request(3, 2, PixelLayout::Rgb8)
        .with_extra_channels(&extras)
        .encode(&[0; 18])
        .unwrap();
    for (view, state) in VIEWS {
        let (image, format) = open_first(&bytes, view, state);
        assert_eq!(format.layout().order(), ChannelOrder::Rgb);
        let mapped = image.map().unwrap();
        assert_eq!(mapped.plane_count(), 2);
        assert_aux_plane(
            &*mapped,
            1,
            &AuxiliaryKind::SpotColor {
                linear_rgba: INK,
                contribution: state,
            },
            &MASK,
        );
        for y in 0..2 {
            let colors = plane_row_f32(&*mapped, 0, y);
            assert_eq!(colors.len(), 9);
            for x in 0..3 {
                let applied = state == ColorContribution::Applied && MASK[y * 3 + x] == 255;
                let expected = if applied {
                    [0.125, 0.25, 0.375]
                } else {
                    [0.0; 3]
                };
                assert_eq!(colors[3 * x..3 * x + 3], expected);
            }
        }
    }
}

#[test]
fn grayscale_spot_collection_matches_libjxl_channel_blend_and_preserves_coverage() {
    for with_alpha in [false, true] {
        let mut extras = Vec::new();
        if with_alpha {
            extras.push(ExtraChannel::from_alpha_buf(&ALPHA, false));
        }
        extras.push(ExtraChannel::spot_color(&MASK, INK));
        let bytes = LosslessConfig::new()
            .with_effort(3)
            .encode_request(3, 2, PixelLayout::Gray8)
            .with_extra_channels(&extras)
            .encode(&[0; 6])
            .unwrap();
        let channels = 1 + usize::from(with_alpha);
        for (view, state) in VIEWS {
            let (image, format) = open_first(&bytes, view, state);
            assert_eq!(
                format.layout().order(),
                if with_alpha {
                    ChannelOrder::GrayAlpha
                } else {
                    ChannelOrder::Gray
                }
            );
            let mapped = image.map().unwrap();
            assert_eq!(mapped.plane_count(), 2 + usize::from(with_alpha));
            if with_alpha {
                assert_aux_plane(
                    &*mapped,
                    1,
                    &AuxiliaryKind::Alpha(AlphaMode::Straight),
                    &ALPHA,
                );
            }
            assert_aux_plane(
                &*mapped,
                1 + usize::from(with_alpha),
                &AuxiliaryKind::SpotColor {
                    linear_rgba: INK,
                    contribution: state,
                },
                &MASK,
            );
            for y in 0..2 {
                let colors = plane_row_f32(&*mapped, 0, y);
                assert_eq!(colors.len(), 3 * channels);
                for x in 0..3 {
                    let i = y * 3 + x;
                    let applied = state == ColorContribution::Applied && MASK[i] == 255;
                    assert_eq!(colors[x * channels], if applied { 0.125 } else { 0.0 });
                    if with_alpha {
                        assert_eq!(colors[x * channels + 1], u8_to_f32(ALPHA[i]));
                    }
                }
            }
        }
    }
}

#[test]
fn cmyk_spot_collection_preserves_cmyk_descriptor_black_alpha_and_spot_planes() {
    let icc = decoder_cmyk_icc();
    let black = [192u8; 6];
    let k = u8_to_f32(192);
    let meta = ImageMetadata::new().with_icc_profile(&icc);
    for with_alpha in [false, true] {
        let mut extras = vec![ExtraChannel::black(&black)];
        if with_alpha {
            extras.push(ExtraChannel::from_alpha_buf(&ALPHA, false));
        }
        extras.push(ExtraChannel::spot_color(&MASK, INK));
        let bytes = LosslessConfig::new()
            .with_effort(3)
            .encode_request(3, 2, PixelLayout::Rgb8)
            .with_extra_channels(&extras)
            .with_metadata(&meta)
            .encode(&[0; 18])
            .unwrap();
        for (view, state) in VIEWS {
            let (image, format) = open_first(&bytes, view, state);
            assert_eq!(format.layout().order(), ChannelOrder::CmykInverted);
            assert!(matches!(
                format.color(),
                ColorSpace::Cmyk { inverted: true, alpha: AlphaMode::None, icc: Some(p), .. }
                    if p.as_ref() == icc.as_slice()
            ));
            let mapped = image.map().unwrap();
            assert_eq!(mapped.plane_count(), 3 + usize::from(with_alpha));
            assert_aux_plane(
                &*mapped,
                1,
                &AuxiliaryKind::Black { inverted: true },
                &black,
            );
            if with_alpha {
                assert_aux_plane(
                    &*mapped,
                    2,
                    &AuxiliaryKind::Alpha(AlphaMode::Straight),
                    &ALPHA,
                );
            }
            assert_aux_plane(
                &*mapped,
                2 + usize::from(with_alpha),
                &AuxiliaryKind::SpotColor {
                    linear_rgba: INK,
                    contribution: state,
                },
                &MASK,
            );
            for y in 0..2 {
                let cmyk = plane_row_f32(&*mapped, 0, y);
                assert_eq!(cmyk.len(), 12);
                for x in 0..3 {
                    let applied = state == ColorContribution::Applied && MASK[y * 3 + x] == 255;
                    let want = if applied {
                        [0.125, 0.25, 0.375, k]
                    } else {
                        [0.0, 0.0, 0.0, k]
                    };
                    assert_eq!(cmyk[4 * x..4 * x + 4], want);
                }
            }
        }
    }
}
