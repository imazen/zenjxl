//! Exercise the public collection API from native encode to mapped coverage.
#![cfg(all(feature = "collections", feature = "encode"))]
use jxl_encoder::{LosslessConfig, PixelLayout, api::ExtraChannel};
use zencodec::{
    CodecSet, ImageFormat, SharedPulse,
    collection::{Composition, ImageRequest, OpenRequest},
    image::{AuxiliaryKind, ColorContribution, Meaning, Row},
    operation::{ImageSummary, PolicySet},
    source::{ReadAtShim, SliceReadAt},
};
use zenjxl::collection::JxlCollectionConfig;
use zenpixels::SpotInterpretation;

#[test]
fn separate_and_composited_outputs_preserve_the_same_ink() {
    let rgb = [0.25, 0.5, 0.75];
    let solidity = 0.5;
    let coverage = [255, 0, 255, 0, 255, 0];
    let extras = [ExtraChannel::spot_color(
        &coverage,
        [rgb[0], rgb[1], rgb[2], solidity],
    )];
    let bytes = LosslessConfig::new()
        .with_effort(3)
        .encode_request(3, 2, PixelLayout::Rgb8)
        .with_extra_channels(&extras)
        .encode(&[0; 18])
        .unwrap();
    let codecs = CodecSet::new().with_collection(JxlCollectionConfig::new(4, 16));
    for (view, state) in [
        (Composition::Uncomposited, ColorContribution::Separate),
        (Composition::Composited, ColorContribution::Applied),
    ] {
        let mut input = ReadAtShim(SliceReadAt::new(&bytes));
        let mut opened = codecs
            .open_collection(
                ImageFormat::Jxl,
                &mut input,
                OpenRequest::new(view, 8),
                PolicySet::new(),
                SharedPulse::default(),
            )
            .unwrap();
        let result = opened.first_image(&ImageRequest::new()).unwrap().unwrap();
        let image = result.output();
        assert_eq!(
            ImageSummary::new(image).applied_spot_colors,
            usize::from(state == ColorContribution::Applied)
        );
        let mapped = image.map().unwrap();
        assert_eq!(mapped.plane_count(), 2);
        let plane = mapped.plane(1).unwrap().unwrap();
        let Meaning::Auxiliary(aux) = plane.meaning else {
            panic!()
        };
        let AuxiliaryKind::SpotColor(ink) = &aux.kind else {
            panic!()
        };
        assert_eq!(ink.contribution(), state);
        let SpotInterpretation::CodecRgb {
            rgb: actual,
            solidity: s,
            ..
        } = ink.interpretation()
        else {
            panic!()
        };
        assert_eq!(*actual, rgb);
        assert_eq!(*s, solidity);
        let color = mapped.plane(0).unwrap().unwrap();
        for y in 0..2 {
            let Row::Bytes(row) = plane.samples.row(y).unwrap() else {
                panic!()
            };
            let Row::Bytes(pixels) = color.samples.row(y).unwrap() else {
                panic!()
            };
            let values: &[f32] = bytemuck::cast_slice(row);
            let colors: &[f32] = bytemuck::cast_slice(pixels);
            assert_eq!(values.len(), 3);
            assert_eq!(colors.len(), 9);
            for x in 0..3 {
                let mask = f32::from(coverage[y * 3 + x]) / 255.;
                assert_eq!(values[x], mask);
                // Black base and exactly representable half-solidity ink.
                let expected = if state == ColorContribution::Applied && mask == 1. {
                    [0.125, 0.25, 0.375]
                } else {
                    [0.; 3]
                };
                assert_eq!(colors[3 * x..3 * x + 3], expected);
            }
        }
    }
}
