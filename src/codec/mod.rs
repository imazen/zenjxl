//! zencodec trait implementations for JPEG XL.
//!
//! Thin adapter layer over the native `zenjxl` encode/decode API.
//!
//! # Trait mapping
//!
//! | zencodec | zenjxl adapter |
//! |----------------|----------------|
//! | `EncoderConfig` | [`JxlEncoderConfig`] |
//! | `EncodeJob` | [`JxlEncodeJob`] |
//! | `Encoder` | [`JxlEncoder`] |
//! | `AnimationFrameEncoder` | [`JxlAnimationFrameEncoder`] |
//! | `DecoderConfig` | [`JxlDecoderConfig`] |
//! | `DecodeJob<'a>` | [`JxlDecodeJob`] |
//! | `Decode` | [`JxlDecoder`] |
//! | `AnimationFrameDecoder` | [`JxlAnimationFrameDecoder`] |

#[cfg(any(feature = "encode", feature = "decode"))]
use alloc::sync::Arc;
#[cfg(any(feature = "encode", feature = "decode"))]
use zencodec::ImageFormat;
#[cfg(any(feature = "encode", feature = "decode"))]
use zenpixels::PixelFormat;

#[cfg(any(feature = "encode", feature = "decode"))]
const GRAY_SRGB_ALPHA: zenpixels::ColorSpace = zenpixels::ColorSpace::gray(
    zenpixels::Transfer::Srgb,
    zenpixels::SignalRange::Full,
    zenpixels::AlphaMode::Straight,
    None,
);

#[cfg(any(feature = "encode", feature = "decode"))]
const GRAY_LINEAR_ALPHA: zenpixels::ColorSpace = zenpixels::ColorSpace::gray(
    zenpixels::Transfer::Linear,
    zenpixels::SignalRange::Full,
    zenpixels::AlphaMode::Straight,
    None,
);

#[cfg(any(feature = "encode", feature = "decode"))]
use crate::error::JxlError;
#[cfg(feature = "encode")]
use whereat::ResultAtExt;

#[cfg(any(feature = "encode", feature = "decode"))]
type At<E> = whereat::At<E>;

#[cfg(feature = "encode")]
use jxl_encoder::{calibrated_jxl_quality, quality_to_distance};

// ── Encoding ────────────────────────────────────────────────────────────────

#[cfg(feature = "encode")]
mod encoding;

#[cfg(feature = "decode")]
pub(crate) mod decoding;

#[cfg(feature = "encode")]
pub use encoding::{
    GainMapData, JxlAnimationFrameEncoder, JxlCustomParams, JxlEncodeJob, JxlEncoder,
    JxlEncoderConfig, JxlRowEncoder,
};

#[cfg(all(feature = "encode", feature = "__expert"))]
pub use encoding::{DistanceSource, JxlEncodePlan, LosslessPlan, LossyPlan};

#[cfg(feature = "decode")]
pub use decoding::{JxlAnimationFrameDecoder, JxlDecodeJob, JxlDecoder, JxlDecoderConfig};

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests;
