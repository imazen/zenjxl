// Copyright (c) Imazen LLC and the JPEG XL Project Authors.
// Licensed under AGPL-3.0-or-later. Commercial licenses at https://www.imazen.io/pricing

//! Lossy JPEG → JXL recompression to a perceptual-quality **target**.
//!
//! Two paths, one closed loop:
//! - **Coarsen** ([`JpegRecompressMethod::Coarsen`]) — the PreserveJxl
//!   coefficient-domain path (from `jxl-encoder`): re-quantize the JPEG's own
//!   DCT coefficients to a coarser same-family scale. Wins at gentle /
//!   near-lossless targets (keeps coefficients, no re-encode overhead).
//! - **Reencode** ([`JpegRecompressMethod::Reencode`]) — decode the source and
//!   re-encode with the full VarDCT encoder (XYB, adaptive quant, big
//!   transforms, CfL). Wins at medium / aggressive targets.
//! - **Auto** ([`JpegRecompressMethod::Auto`]) — the **router**: run both to the
//!   target and keep the smaller. Beats either single path (the crossover is
//!   content- and target-dependent; see jxl-encoder
//!   `docs/JPEG_LOSSY_RECOMPRESSION.md`).
//!
//! The native encoder owns the search. The facade supplies JPEG XL decode
//! and accepts a [`RelativeScorer`] over decoded RGB8 for a caller-chosen
//! quality metric.
//!
//! Targets here are **relative** (generation loss vs the source's own decoded
//! pixels): the reference is the lossless transcode (scale 1.0), which is also
//! the **input** to the Reencode path — so both paths score against the *same*
//! reference and the comparison is apples-to-apples. Inferred
//! (absolute-vs-original) targeting layers on top via the source-quality floor
//! calibration.
//!
//! Requires the `jpeg-lossy` cargo feature.

use alloc::{string::ToString, vec::Vec};

pub use jxl_encoder::jpeg::{
    InferredMetric, JpegRecompressMethod, QualityTarget, RelativeScorer, predict_inferred_floor,
};
use jxl_encoder::jpeg::{
    JpegRecompress, JpegRecompressError, encode_jpeg_recompress_auto_codestream,
};
use zenpixels::PixelFormat;

use crate::decode::decode;
use crate::error::JxlError;

type At<E> = whereat::At<E>;

/// Recompress a JPEG to the smallest output meeting a **relative** quality
/// target via the chosen [`JpegRecompressMethod`], returning the bare JXL
/// codestream.
///
/// `target` is the score level in `scorer`'s units; `higher_is_better` gives the
/// metric direction. Each path bisects its quality knob (Coarsen: coarsening
/// scale; Reencode: VarDCT distance) for the coarsest setting still meeting the
/// target, scored against the lossless-transcode reference. `Auto` runs both and
/// keeps the smaller. If the target is unreachable (too strict for a path), that
/// path returns the lossless transcode (the floor — never larger, never worse).
///
/// Cost: ~10–14 encode+decode+score probes per path (so ~2× for `Auto`).
/// Requires the `jpeg-lossy` feature.
pub fn recompress_jpeg_lossy(
    jpeg_bytes: &[u8],
    method: JpegRecompressMethod,
    target: f32,
    higher_is_better: bool,
    scorer: &RelativeScorer<'_>,
    effort: u8,
) -> Result<Vec<u8>, At<JxlError>> {
    recompress_jpeg_lossy_target(
        jpeg_bytes,
        method,
        QualityTarget::Relative {
            level: target,
            higher_is_better,
        },
        scorer,
        effort,
    )
}

/// Convenience: [`recompress_jpeg_lossy`] with [`JpegRecompressMethod::Coarsen`]
/// (the coefficient-domain PreserveJxl path only).
pub fn recompress_jpeg_lossy_relative(
    jpeg_bytes: &[u8],
    target: f32,
    higher_is_better: bool,
    scorer: &RelativeScorer<'_>,
    effort: u8,
) -> Result<Vec<u8>, At<JxlError>> {
    recompress_jpeg_lossy(
        jpeg_bytes,
        JpegRecompressMethod::Coarsen,
        target,
        higher_is_better,
        scorer,
        effort,
    )
}

/// Recompress to a [`QualityTarget`] via the chosen [`JpegRecompressMethod`].
///
/// `Relative` runs the loop directly. `Inferred` first applies the
/// **achievability clamp**: if the absolute target is *better* than the source's
/// floor it cannot be reached (you can't recover detail the source discarded), so
/// the lossless transcode (the floor — smallest output preserving the source)
/// ships; otherwise the loop aims at `relative_target`. Requires the `jpeg-lossy`
/// feature.
pub fn recompress_jpeg_lossy_target(
    jpeg_bytes: &[u8],
    method: JpegRecompressMethod,
    target: QualityTarget,
    scorer: &RelativeScorer<'_>,
    effort: u8,
) -> Result<Vec<u8>, At<JxlError>> {
    JpegRecompress::new(method, target, effort)
        .encode(jpeg_bytes, decode_rgb8, scorer)
        .map_err(map_recompress_error)
}

fn map_recompress_error(error: JpegRecompressError<At<JxlError>>) -> At<JxlError> {
    match error {
        JpegRecompressError::Encode(error) => error.map_error(JxlError::Encode),
        JpegRecompressError::Decode(error) => error,
        other => whereat::at!(JxlError::Encode(jxl_encoder::EncodeError::Internal {
            message: other.to_string(),
        })),
    }
}

/// Thin wrapper: PreserveJxl coarsen at an explicit `scale` (no quality loop),
/// applying the bundled deadzone + chroma policy. `scale <= 1.0` is the lossless
/// transcode. Exposed so callers that already know the scale (or drive their own
/// loop) can reach the coefficient-domain path through the codec wrapper.
pub fn recompress_jpeg_coarsen(
    jpeg_bytes: &[u8],
    scale: f32,
    effort: u8,
) -> Result<Vec<u8>, At<JxlError>> {
    encode_jpeg_recompress_auto_codestream(jpeg_bytes, scale, effort, None, None)
        .map_err(|e| whereat::at!(JxlError::Encode(jxl_encoder::EncodeError::from(e))))
}

/// Decode a bare JXL codestream to tightly-packed RGB8 + dimensions.
fn decode_rgb8(codestream: &[u8]) -> Result<(Vec<u8>, u32, u32), At<JxlError>> {
    let out = decode(codestream, None, &[PixelFormat::RGB8_SRGB])?;
    let w = out.info.width;
    let h = out.info.height;
    let pixels = out
        .pixels
        .into_vec::<u8>()
        .map_err(|error| whereat::at!(JxlError::OutOfMemory(error.to_string())))?;
    Ok((pixels, w, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_decode_error_keeps_its_facade_variant_and_trace() {
        let error = whereat::at!(JxlError::UnexpectedEof(
            "incomplete JPEG XL candidate".into()
        ));
        let trace = error.full_trace().to_string();
        let returned = map_recompress_error(JpegRecompressError::Decode(error));
        assert!(matches!(
            returned.error(),
            JxlError::UnexpectedEof(message) if message == "incomplete JPEG XL candidate"
        ));
        assert_eq!(returned.full_trace().to_string(), trace);
    }
}
