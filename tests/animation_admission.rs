//! Admission of an animation with hidden reference headers.
#![cfg(all(feature = "decode", feature = "zencodec"))]

use std::borrow::Cow;
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex, PoisonError};

use jxl::api::{JxlDecoder, JxlDecoderLimits, JxlDecoderOptions, ProcessingResult};
use zencodec::decode::{
    AnimationFrameDecoder, DecodeJob, DecodeRowSink, DecoderConfig, RowStrip, SinkError,
};
use zencodec::errors::{ErrorCategory, LimitKind, ResourceError};
use zencodec::how_far::{Stop, StopOnly, StopReason};
use zencodec::{At, CodecError, ResourceLimits, SharedPulse};
use zenjxl::{JxlDecoderConfig, JxlError};

const VISIBLE: u32 = 6;
const HEADERS: u64 = 7;

fn fixture() -> Vec<u8> {
    read_fixture("animation_seek_keyframe_then_patches.jxl")
}

fn read_fixture(name: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../zenjxl-decoder/zenjxl-decoder/resources/test")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

fn config(headers: u64) -> JxlDecoderConfig {
    JxlDecoderConfig::new().with_level10_animation(NonZeroU64::new(headers).unwrap())
}

fn assert_header_limit(error: &jxl::api::Error, expected: u64) {
    assert!(
        matches!(error, jxl::api::Error::LimitExceeded {
        resource: "frame_headers", actual, limit,
    } if *actual == expected + 1 && *limit == expected),
        "{error:?}"
    );
}

struct NoRows;
impl DecodeRowSink for NoRows {
    fn begin(&mut self, _: u32, _: u32, _: zenpixels::PixelFormat) -> Result<(), SinkError> {
        panic!("failed animation must not begin the sink")
    }

    fn provide_next_buffer(
        &mut self,
        _: RowStrip,
        _: &zenpixels::PixelFormat,
    ) -> Result<zenpixels::PixelViewMut<'_>, SinkError> {
        panic!("failed animation must not publish rows")
    }
}

#[test]
fn level10_still_fallback_keeps_the_handle_header_budget() {
    let data = read_fixture("with_preview.jxl");
    let open = |config: JxlDecoderConfig| {
        config
            .job()
            .animation_frame_decoder(Cow::Borrowed(&data), &[])
            .expect("the opener reads image info without charging a frame header")
    };
    let mut baseline = open(JxlDecoderConfig::new());
    let mut exact_fit = open(config(2));
    let expected = baseline.render_next_frame_owned(None).unwrap().unwrap();
    let frame = exact_fit.render_next_frame_owned(None).unwrap().unwrap();
    let pixels = frame.pixels();
    assert_eq!((pixels.width(), pixels.height()), (64, 64));
    assert_eq!(frame.frame_index(), 0);
    assert_eq!(frame.duration(), expected.duration());
    assert_eq!(pixels.format(), expected.pixels().format());
    assert_eq!(
        pixels.to_contiguous_bytes().unwrap(),
        expected.pixels().to_contiguous_bytes().unwrap()
    );
    assert!(baseline.render_next_frame_owned(None).unwrap().is_none());
    assert!(exact_fit.render_next_frame_owned(None).unwrap().is_none());

    let mut short = open(config(1));
    let Err(first) = short.render_next_frame(None) else {
        panic!("a preview plus the still need two headers");
    };
    for error in [
        first,
        short.render_next_frame_owned(None).unwrap_err(),
        short
            .render_next_frame_to_sink(None, &mut NoRows)
            .unwrap_err(),
    ] {
        let Some(JxlError::Decode(native)) = zencodec::find_cause::<JxlError>(&error) else {
            panic!("missing native header limit: {error:?}");
        };
        assert_header_limit(native, 1);
    }
    assert_eq!(short.frame_count(), None);
}

#[test]
fn hidden_header_budget_is_per_handle_and_independent_of_displayed_frames() {
    let data = fixture();
    let open = |config: JxlDecoderConfig, limits| {
        config
            .job()
            .with_limits(limits)
            .animation_frame_decoder(Cow::Borrowed(&data), &[])
            .unwrap()
    };
    let mut baseline = open(JxlDecoderConfig::new(), ResourceLimits::none());
    let mut exact = open(
        config(HEADERS),
        ResourceLimits::none().with_max_frames(VISIBLE),
    );
    for index in 0..VISIBLE {
        let expected = baseline.render_next_frame_owned(None).unwrap().unwrap();
        let frame = exact.render_next_frame_owned(None).unwrap().unwrap();
        assert_eq!(frame.frame_index(), index);
        assert_eq!(frame.duration(), expected.duration());
        assert_eq!(frame.pixels().format(), expected.pixels().format());
        assert_eq!(
            frame.pixels().to_contiguous_bytes().unwrap(),
            expected.pixels().to_contiguous_bytes().unwrap()
        );
    }
    assert!(exact.render_next_frame_owned(None).unwrap().is_none());
    assert!(baseline.render_next_frame_owned(None).unwrap().is_none());

    let mut short = open(config(HEADERS - 1), ResourceLimits::none());
    let retry_stop = StopOnly::new(StopAfter::new(0, StopReason::TimedOut));
    for error in [
        short.render_next_frame(None).err().unwrap(),
        short
            .render_next_frame_owned(Some(&retry_stop))
            .unwrap_err(),
        short
            .render_next_frame_to_sink(Some(&retry_stop), &mut NoRows)
            .unwrap_err(),
    ] {
        let Some(JxlError::Decode(native)) = zencodec::find_cause::<JxlError>(&error) else {
            panic!("missing native header limit: {error:?}");
        };
        assert_header_limit(native, HEADERS - 1);
    }
    let mut short = open(
        config(HEADERS),
        ResourceLimits::none().with_max_frames(VISIBLE - 1),
    );
    let error = short.render_next_frame_owned(None).unwrap_err();
    assert_eq!(
        error.error().category(),
        ErrorCategory::Resource(ResourceError::Limits(LimitKind::Frames))
    );
}

fn advance<S, T>(
    mut state: S,
    input: &mut &[u8],
    chunk: usize,
    mut process: impl FnMut(S, &mut &[u8]) -> Result<ProcessingResult<T, S>, At<jxl::api::Error>>,
) -> Result<T, At<jxl::api::Error>> {
    let mut pending: usize = 0;
    loop {
        pending = pending.saturating_add(chunk).min(input.len());
        let mut offered = &input[..pending];
        let result = process(state, &mut offered)?;
        let consumed = pending - offered.len();
        *input = &input[consumed..];
        pending -= consumed;
        match result {
            ProcessingResult::Complete { result } => return Ok(result),
            ProcessingResult::NeedsMoreInput { fallback, .. } => {
                assert!(consumed > 0 || pending < input.len(), "native scan stalled");
                state = fallback;
            }
        }
    }
}

#[test]
fn native_partial_retries_and_seek_keep_header_accounting() {
    let data = fixture();
    let options = |headers| {
        JxlDecoderOptions::default()
            .with_scan_frames_only(true)
            .with_limits(JxlDecoderLimits::default().with_max_frame_headers(headers))
    };
    for chunk in [1, 17, usize::MAX] {
        let mut input = data.as_slice();
        let init = JxlDecoder::new(options(HEADERS));
        let mut decoder = advance(init, &mut input, chunk, |d, i| d.process(i)).unwrap();
        while decoder.has_more_frames() {
            let frame = advance(decoder, &mut input, chunk, |d, i| d.process(i)).unwrap();
            decoder = advance(frame, &mut input, chunk, |d, i| d.skip_frame(i)).unwrap();
        }
        assert_eq!(decoder.scanned_frames().len(), VISIBLE as usize);
        let target = decoder.scanned_frames()[0].seek_target.unwrap();
        decoder.try_start_new_frame(target).unwrap();
        let mut replay = &data[target.decode_start_file_offset as usize..];
        let error = advance(decoder, &mut replay, chunk, |d, i| d.process(i))
            .err()
            .unwrap();
        assert_header_limit(error.error(), HEADERS);
    }
}

#[test]
fn level10_animation_keeps_caller_input_canvas_and_memory_limits() {
    let data = fixture();
    for (limits, expected) in [
        (
            ResourceLimits::none().with_max_input_bytes(data.len() as u64 - 1),
            LimitKind::InputSize,
        ),
        (ResourceLimits::none().with_max_width(63), LimitKind::Width),
        (
            ResourceLimits::none().with_max_height(63),
            LimitKind::Height,
        ),
    ] {
        let error = config(HEADERS)
            .job()
            .with_limits(limits)
            .animation_frame_decoder(Cow::Borrowed(&data), &[])
            .err()
            .unwrap();
        assert_eq!(
            error.error().category(),
            ErrorCategory::Resource(ResourceError::Limits(expected))
        );
    }
    let error = config(HEADERS)
        .job()
        .with_limits(ResourceLimits::none().with_max_pixels(4095))
        .animation_frame_decoder(Cow::Borrowed(&data), &[])
        .err()
        .unwrap();
    assert!(matches!(
        zencodec::find_cause::<JxlError>(&error),
        Some(JxlError::Decode(jxl::api::Error::LimitExceeded {
            resource: "pixels",
            actual: 4096,
            limit: 4095,
        }))
    ));
    let mut decoder = config(HEADERS)
        .job()
        .with_limits(ResourceLimits::none().with_max_memory(1))
        .animation_frame_decoder(Cow::Borrowed(&data), &[])
        .unwrap();
    let error = decoder
        .render_next_frame_to_sink(None, &mut NoRows)
        .unwrap_err();
    assert_eq!(
        error.error().category(),
        ErrorCategory::Resource(ResourceError::Limits(LimitKind::Memory))
    );
}

#[derive(Clone)]
struct StopAfter {
    remaining: Arc<Mutex<usize>>,
    reason: StopReason,
}

impl StopAfter {
    fn new(remaining: usize, reason: StopReason) -> Self {
        Self {
            remaining: Arc::new(Mutex::new(remaining)),
            reason,
        }
    }

    fn allow(&self, remaining: usize) {
        *self
            .remaining
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = remaining;
    }

    fn remaining(&self) -> usize {
        *self
            .remaining
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl Stop for StopAfter {
    fn check(&self) -> Result<(), StopReason> {
        let mut remaining = self
            .remaining
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *remaining = remaining.checked_sub(1).ok_or(self.reason)?;
        Ok(())
    }
}

fn assert_stop(error: At<CodecError>, reason: StopReason) {
    assert_eq!(error.error().category(), ErrorCategory::Stopped(reason));
    assert!(
        matches!(zencodec::find_cause::<JxlError>(&error), Some(JxlError::Cancelled(actual)) if *actual == reason)
    );
}

#[test]
fn animation_retains_job_and_call_stop_reasons_before_and_during_work() {
    let data = fixture();
    for reason in [StopReason::Cancelled, StopReason::TimedOut] {
        let stopped = StopAfter::new(0, reason);
        let error = config(HEADERS)
            .job()
            .with_pulse(SharedPulse::new(StopOnly::new(stopped.clone())))
            .animation_frame_decoder(Cow::Borrowed(&data), &[])
            .err()
            .unwrap();
        assert_stop(error, reason);

        let active = StopAfter::new(usize::MAX, reason);
        let mut job = config(HEADERS)
            .job()
            .with_pulse(SharedPulse::new(StopOnly::new(active.clone())))
            .animation_frame_decoder(Cow::Borrowed(&data), &[])
            .unwrap();
        active.allow(8);
        assert_stop(job.render_next_frame_owned(None).unwrap_err(), reason);
        active.allow(usize::MAX);
        assert_stop(job.render_next_frame(None).err().unwrap(), reason);

        let mut call = config(HEADERS)
            .job()
            .animation_frame_decoder(Cow::Borrowed(&data), &[])
            .unwrap();
        assert_stop(
            call.render_next_frame(Some(&StopOnly::borrowed(&stopped)))
                .err()
                .unwrap(),
            reason,
        );
        let pulse = StopOnly::new(StopAfter::new(8, reason));
        assert_stop(
            call.render_next_frame_to_sink(Some(&pulse), &mut NoRows)
                .unwrap_err(),
            reason,
        );
        assert_stop(call.render_next_frame_owned(None).unwrap_err(), reason);
    }
}

#[test]
fn nonshareable_render_pulse_honors_preflight_in_flight_cached_and_live_paths() {
    let data = fixture();
    // Reference frames decoded without per-call stop.
    let mut ref_dec = config(HEADERS)
        .job()
        .animation_frame_decoder(Cow::Borrowed(&data), &[])
        .unwrap();
    let mut ref_frames = Vec::new();
    while let Some(frame) = ref_dec.render_next_frame_owned(None).unwrap() {
        ref_frames.push(frame);
    }
    let total_frames = ref_frames.len() as u32;
    assert!(total_frames >= 2);
    assert_eq!(ref_dec.frame_count(), Some(total_frames));

    for reason in [StopReason::Cancelled, StopReason::TimedOut] {
        // 1. Preflight stop on a borrowed non-shareable pulse refuses before
        //    entering native eager work; handle remains clean and retries succeed
        //    using a live borrowed non-shareable pulse.
        let job_stop = StopAfter::new(usize::MAX, reason);
        let mut decoder = config(HEADERS)
            .job()
            .with_pulse(SharedPulse::new(StopOnly::new(job_stop.clone())))
            .animation_frame_decoder(Cow::Borrowed(&data), &[])
            .unwrap();
        let pre_tripped = StopAfter::new(0, reason);
        let borrowed_tripped = StopOnly::borrowed(&pre_tripped);
        for error in [
            decoder
                .render_next_frame(Some(&borrowed_tripped))
                .err()
                .unwrap(),
            decoder
                .render_next_frame_owned(Some(&borrowed_tripped))
                .unwrap_err(),
            decoder
                .render_next_frame_to_sink(Some(&borrowed_tripped), &mut NoRows)
                .unwrap_err(),
        ] {
            assert_stop(error, reason);
        }
        assert_eq!(decoder.frame_count(), None);

        // Live non-shareable borrowed pulse decodes exact frame 0 and preserves
        // immutable frame_count across frame consumption.
        let live_stop = StopAfter::new(usize::MAX, reason);
        let live_before = live_stop.remaining();
        let borrowed_live = StopOnly::borrowed(&live_stop);
        let first = decoder
            .render_next_frame_owned(Some(&borrowed_live))
            .unwrap()
            .unwrap();
        assert_eq!(first.frame_index(), 0);
        assert_eq!(
            first.pixels().to_contiguous_bytes().unwrap().as_ref(),
            ref_frames[0]
                .pixels()
                .to_contiguous_bytes()
                .unwrap()
                .as_ref()
        );
        assert!(
            live_stop.remaining() < live_before - 2,
            "borrowed non-shareable pulse must be polled inside native eager decode"
        );
        assert_eq!(decoder.frame_count(), Some(total_frames));

        // 2. Cached-frame stop on a borrowed non-shareable pulse does not consume
        //    the next buffered frame or poison the handle; retrying live delivers it.
        assert_stop(
            decoder
                .render_next_frame_owned(Some(&borrowed_tripped))
                .unwrap_err(),
            reason,
        );
        assert_eq!(decoder.frame_count(), Some(total_frames));
        let next = decoder
            .render_next_frame_owned(Some(&borrowed_live))
            .unwrap()
            .unwrap();
        assert_eq!(next.frame_index(), 1);
        assert_eq!(
            next.pixels().to_contiguous_bytes().unwrap().as_ref(),
            ref_frames[1]
                .pixels()
                .to_contiguous_bytes()
                .unwrap()
                .as_ref()
        );
        assert_eq!(decoder.frame_count(), Some(total_frames));

        // 3. In-flight native cancellation with a borrowed non-shareable pulse
        //    (alive at preflight, tripping inside actual native decode): surfaces
        //    the exact original StopReason and leaves the handle terminally failed
        //    so subsequent calls cannot restart native header-work accounting.
        let mut inflight = config(HEADERS)
            .job()
            .animation_frame_decoder(Cow::Borrowed(&data), &[])
            .unwrap();
        let trip_mid = StopAfter::new(4, reason);
        let borrowed_mid = StopOnly::borrowed(&trip_mid);
        assert_stop(
            inflight
                .render_next_frame_owned(Some(&borrowed_mid))
                .unwrap_err(),
            reason,
        );
        assert_eq!(trip_mid.remaining(), 0, "stop must trip inside native work");
        assert_eq!(inflight.frame_count(), None);
        // Terminal after native mutation: even a live pulse or None returns the same stop.
        assert_stop(inflight.render_next_frame_owned(None).unwrap_err(), reason);
        assert_stop(
            inflight
                .render_next_frame(Some(&borrowed_live))
                .err()
                .unwrap(),
            reason,
        );
    }
}
