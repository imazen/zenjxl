use super::{At, EncodeOutput, PixelFormat, PixelView, UnsupportedOperation, map_native_job_error};
use zencodec::CodecError;
use zencodec::animation::FrameDuration;
use zencodec::encode::{AnimationFrameEncoder, AnimationOutputTiming};

/// JPEG XL animation frame encoder with exact durations and finish-only output.
///
/// The native job buffers frames with a rational clock, checks cumulative
/// input and output limits, and uses the retained frame color and HDR
/// information when producing the final file. Both the job pulse and the
/// pulse passed with each operation can stop the encode.
pub struct JxlAnimationFrameEncoder {
    pub(super) native: jxl_encoder::codec::JxlAnimationFrameEncoder,
}

impl AnimationFrameEncoder for JxlAnimationFrameEncoder {
    type Error = At<CodecError>;

    fn reject(op: UnsupportedOperation) -> Self::Error {
        map_native_job_error(jxl_encoder::codec::JxlAnimationFrameEncoder::reject(op))
    }

    fn begin(
        &mut self,
        width: u32,
        height: u32,
        format: PixelFormat,
        frame_count: Option<u32>,
    ) -> Result<AnimationOutputTiming, Self::Error> {
        self.native
            .begin(width, height, format, frame_count)
            .map_err(map_native_job_error)
    }

    fn push_frame(
        &mut self,
        pixels: PixelView<'_>,
        duration: FrameDuration,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<FrameDuration, Self::Error> {
        self.native
            .push_frame(pixels, duration, pulse)
            .map_err(map_native_job_error)
    }

    fn push_frame_exact(
        &mut self,
        pixels: PixelView<'_>,
        duration: FrameDuration,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), Self::Error> {
        self.native
            .push_frame_exact(pixels, duration, pulse)
            .map_err(map_native_job_error)
    }

    fn finish(self, pulse: Option<&dyn zencodec::Pulse>) -> Result<EncodeOutput, Self::Error> {
        self.native.finish(pulse).map_err(map_native_job_error)
    }
}
