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

struct CheckingSink {
    expected: Vec<u8>,
    width: u32,
    height: u32,
    fmt: Option<zenpixels::PixelFormat>,
    buf: Vec<u8>,
    finished: bool,
}

impl CheckingSink {
    fn new(width: u32, height: u32, expected: Vec<u8>) -> Self {
        Self {
            expected,
            width,
            height,
            fmt: None,
            buf: Vec::new(),
            finished: false,
        }
    }
}

impl DecodeRowSink for CheckingSink {
    fn begin(&mut self, w: u32, h: u32, fmt: zenpixels::PixelFormat) -> Result<(), SinkError> {
        assert_eq!((w, h), (self.width, self.height));
        let bpp = fmt.layout().bytes_per_pixel();
        self.buf = vec![0u8; w as usize * h as usize * bpp];
        self.fmt = Some(fmt);
        Ok(())
    }

    fn provide_next_buffer(
        &mut self,
        strip: RowStrip,
        _fmt: &zenpixels::PixelFormat,
    ) -> Result<zenpixels::PixelViewMut<'_>, SinkError> {
        let fmt = self.fmt.as_ref().expect("begin called");
        let stride = self.width as usize * fmt.layout().bytes_per_pixel();
        let start = strip.y as usize * stride;
        let end = start + strip.height as usize * stride;
        zenpixels::PixelViewMut::new(
            &mut self.buf[start..end],
            self.width,
            strip.height,
            stride,
            fmt,
        )
        .map_err(|e| -> SinkError { e.to_string().into() })
    }

    fn finish(&mut self) -> Result<(), SinkError> {
        assert_eq!(self.buf, self.expected);
        self.finished = true;
        Ok(())
    }
}

/// Non-gameable O(1)-canvas streaming proof: a 24-frame 512x512 RGB8 animation
/// occupies 18 MiB uncompressed (0.75 MiB/frame), yet decodes cleanly under an
/// 8 MiB `max_memory` budget through borrowed, owned, and sink renderers.
#[cfg(feature = "encode")]
#[test]
fn streaming_animation_decodes_24_frames_under_tight_o1_memory_cap() {
    use zencodec::animation::FrameDuration;
    use zencodec::encode::{AnimationFrameEncoder, EncodeJob, EncoderConfig, Fidelity};
    use zenjxl::JxlEncoderConfig;
    use zenpixels::{PixelFormat, PixelView};

    let width = 512u32;
    let height = 512u32;
    let frame_count = 24u32;
    let stride = width as usize * 3;
    let frame_bytes = stride * height as usize;
    assert_eq!(frame_bytes, 786_432);
    assert_eq!(frame_bytes * frame_count as usize, 18_874_368);

    let make_frame = |idx: u32| -> Vec<u8> {
        let mut buf = vec![0u8; frame_bytes];
        let base_r = (idx * 11) as u8;
        let base_g = (idx * 29 + 7) as u8;
        let base_b = (idx * 53 + 13) as u8;
        for y in 0..height as usize {
            let row_start = y * stride;
            let band = ((y / 32) as u8).wrapping_mul(17);
            for x in 0..width as usize {
                let p = row_start + x * 3;
                buf[p] = base_r.wrapping_add(band);
                buf[p + 1] = base_g.wrapping_add((x / 32) as u8);
                buf[p + 2] = base_b;
            }
        }
        buf
    };

    let mut enc = JxlEncoderConfig::new()
        .with_fidelity(Fidelity::Lossless)
        .job()
        .with_limits(ResourceLimits::none().with_threading(zencodec::ThreadingPolicy::Sequential))
        .animation_frame_encoder()
        .unwrap();
    let duration = FrameDuration::from_millis(40);
    let rgb8 = PixelFormat::RGB8_SRGB;
    for idx in 0..frame_count {
        let raw = make_frame(idx);
        let view = PixelView::new(&raw, width, height, stride, &rgb8).unwrap();
        enc.push_frame(view, duration, None).unwrap();
    }
    let encoded = AnimationFrameEncoder::finish(enc, None).unwrap();

    // 8 MiB is well below the 18 MiB uncompressed all-frames footprint, yet
    // accommodates the O(1) single-canvas output plus native working set.
    let tight_o1_cap = 8 * 1024 * 1024u64;
    let limits = ResourceLimits::none()
        .with_threading(zencodec::ThreadingPolicy::Sequential)
        .with_max_memory(tight_o1_cap);
    let preferred = [PixelFormat::RGB8_SRGB];

    // 1. Borrowed `render_next_frame`
    let mut borrowed_dec = JxlDecoderConfig::new()
        .job()
        .with_limits(limits)
        .animation_frame_decoder(Cow::Borrowed(encoded.data()), &preferred)
        .unwrap();
    for idx in 0..frame_count {
        let frame = borrowed_dec.render_next_frame(None).unwrap().unwrap();
        assert_eq!(frame.frame_index(), idx);
        assert_eq!(frame.duration(), duration);
        assert_eq!(
            frame.pixels().to_contiguous_bytes().unwrap().as_ref(),
            make_frame(idx).as_slice()
        );
        assert_eq!(borrowed_dec.frame_count(), Some(frame_count));
    }
    assert!(borrowed_dec.render_next_frame(None).unwrap().is_none());

    // 2. Owned `render_next_frame_owned`
    let mut owned_dec = JxlDecoderConfig::new()
        .job()
        .with_limits(limits)
        .animation_frame_decoder(Cow::Borrowed(encoded.data()), &preferred)
        .unwrap();
    for idx in 0..frame_count {
        let frame = owned_dec.render_next_frame_owned(None).unwrap().unwrap();
        assert_eq!(frame.frame_index(), idx);
        assert_eq!(frame.duration(), duration);
        assert_eq!(
            frame.pixels().to_contiguous_bytes().unwrap().as_ref(),
            make_frame(idx).as_slice()
        );
    }
    assert!(owned_dec.render_next_frame_owned(None).unwrap().is_none());

    // 3. Sink `render_next_frame_to_sink`
    let mut sink_dec = JxlDecoderConfig::new()
        .job()
        .with_limits(limits)
        .animation_frame_decoder(Cow::Borrowed(encoded.data()), &preferred)
        .unwrap();
    for idx in 0..frame_count {
        let mut sink = CheckingSink::new(width, height, make_frame(idx));
        let info = sink_dec
            .render_next_frame_to_sink(None, &mut sink)
            .unwrap()
            .unwrap();
        assert!(sink.finished);
        assert_eq!(info.frame.unwrap().frame_index, idx);
    }
    assert!(
        sink_dec
            .render_next_frame_to_sink(None, &mut NoRows)
            .unwrap()
            .is_none()
    );

    // 4. Cap below one single 512x512 RGB8 canvas (768 KiB) must still fail upfront.
    let mut too_small = JxlDecoderConfig::new()
        .job()
        .with_limits(ResourceLimits::none().with_max_memory(512 * 1024))
        .animation_frame_decoder(Cow::Borrowed(encoded.data()), &preferred)
        .unwrap();
    let err = too_small.render_next_frame_owned(None).unwrap_err();
    assert_eq!(
        err.error().category(),
        ErrorCategory::Resource(ResourceError::Limits(LimitKind::Memory))
    );
}

#[test]
fn mid_animation_borrowed_pulse_cancels_inside_native_work_and_latches() {
    let data = fixture();
    for reason in [StopReason::Cancelled, StopReason::TimedOut] {
        let mut dec = config(HEADERS)
            .job()
            .animation_frame_decoder(Cow::Borrowed(&data), &[])
            .unwrap();

        let live_stop = StopAfter::new(usize::MAX, reason);
        let live_pulse = StopOnly::borrowed(&live_stop);
        let f0 = dec
            .render_next_frame_owned(Some(&live_pulse))
            .unwrap()
            .unwrap();
        let f1 = dec
            .render_next_frame_owned(Some(&live_pulse))
            .unwrap()
            .unwrap();
        assert_eq!(f0.frame_index(), 0);
        assert_eq!(f1.frame_index(), 1);
        assert_eq!(dec.frame_count(), Some(VISIBLE));

        // Allow preflight + frame-header entry, then trip inside native frame 2 decode.
        let mid_stop = StopAfter::new(3, reason);
        let mid_pulse = StopOnly::borrowed(&mid_stop);
        let err = dec.render_next_frame_owned(Some(&mid_pulse)).unwrap_err();
        assert_stop(err, reason);
        assert_eq!(
            mid_stop.remaining(),
            0,
            "borrowed pulse must trip inside native frame 2 work"
        );

        // Once cancelled mid-frame, the handle is terminally latched even for live retries.
        assert_stop(dec.render_next_frame_owned(None).unwrap_err(), reason);
        assert_stop(
            dec.render_next_frame(Some(&live_pulse)).err().unwrap(),
            reason,
        );
        assert_stop(
            dec.render_next_frame_to_sink(Some(&live_pulse), &mut NoRows)
                .unwrap_err(),
            reason,
        );
    }
}

#[test]
fn streaming_animation_enforces_max_total_pixels_and_max_animation_ms_upfront() {
    let data = fixture();

    // `animation_seek_keyframe_then_patches.jxl` is 64x64 with VISIBLE=6 frames (24,576 total px).
    let mut too_many_pixels = config(HEADERS)
        .job()
        .with_limits(ResourceLimits::none().with_max_total_pixels(64 * 64 * u64::from(VISIBLE - 1)))
        .animation_frame_decoder(Cow::Borrowed(&data), &[])
        .unwrap();
    let err = too_many_pixels.render_next_frame_owned(None).unwrap_err();
    assert_eq!(
        err.error().category(),
        ErrorCategory::Resource(ResourceError::Limits(LimitKind::TotalPixels))
    );
    assert_eq!(too_many_pixels.frame_count(), None);
    // Failure is latched on retry.
    let retry = too_many_pixels
        .render_next_frame_to_sink(None, &mut NoRows)
        .unwrap_err();
    assert_eq!(
        retry.error().category(),
        ErrorCategory::Resource(ResourceError::Limits(LimitKind::TotalPixels))
    );

    // Tight animation duration cap rejects upfront before yielding frame 0.
    let mut too_long = config(HEADERS)
        .job()
        .with_limits(ResourceLimits::none().with_max_animation_ms(1))
        .animation_frame_decoder(Cow::Borrowed(&data), &[])
        .unwrap();
    let err = too_long.render_next_frame_owned(None).unwrap_err();
    assert_eq!(
        err.error().category(),
        ErrorCategory::Resource(ResourceError::Limits(LimitKind::Duration))
    );
    assert_eq!(too_long.frame_count(), None);
}

#[test]
fn streaming_animation_exact_parity_across_blend_dispose_fixtures_and_start_frame() {
    use jxl::api::{JxlColorType, JxlDataFormat, JxlOutputBuffer, JxlPixelFormat};

    for (name, max_headers, min_frames) in [
        ("animation_seek_keyframe_then_patches.jxl", 32u64, 2usize),
        ("animation_seek_sprite_sheets.jxl", 64u64, 2usize),
        ("animation_seek_noise_references.jxl", 64u64, 2usize),
        ("animation_seek_interrupted.jxl", 64u64, 2usize),
        ("issue772_blendbug.jxl", 64u64, 1usize),
    ] {
        let data = read_fixture(name);

        // Native reference decode in RGBA8.
        let mut input = data.as_slice();
        let mut native_opts = JxlDecoderOptions::default();
        native_opts.limits = jxl::api::JxlDecoderLimits::unlimited();
        let mut native = match JxlDecoder::new(native_opts).process(&mut input).unwrap() {
            ProcessingResult::Complete { result } => result,
            ProcessingResult::NeedsMoreInput { .. } => panic!("{name}: truncated header"),
        };
        let info = native.basic_info().clone();
        let (w, h) = info.size;
        native.set_pixel_format(JxlPixelFormat {
            color_type: JxlColorType::Rgba,
            color_data_format: Some(JxlDataFormat::U8 { bit_depth: 8 }),
            extra_channel_format: vec![None; info.extra_channels.len()],
        });
        let mut native_frames: Vec<Vec<u8>> = Vec::new();
        while native.has_more_frames() {
            let fi = match native.process(&mut input).unwrap() {
                ProcessingResult::Complete { result } => result,
                ProcessingResult::NeedsMoreInput { .. } => panic!("{name}: truncated frame header"),
            };
            let mut buf = vec![0u8; w * h * 4];
            let out = JxlOutputBuffer::new(&mut buf, h, w * 4);
            native = match fi.process(&mut input, &mut [out]).unwrap() {
                ProcessingResult::Complete { result } => result,
                ProcessingResult::NeedsMoreInput { .. } => panic!("{name}: truncated frame pixels"),
            };
            native_frames.push(buf);
        }
        assert!(
            native_frames.len() >= min_frames,
            "{name}: expected at least {min_frames} frame(s), got {}",
            native_frames.len()
        );

        let preferred = [zenpixels::PixelFormat::RGBA8_SRGB];
        let mut owned_dec = config(max_headers)
            .job()
            .animation_frame_decoder(Cow::Borrowed(&data), &preferred)
            .unwrap();
        let mut borrowed_dec = config(max_headers)
            .job()
            .animation_frame_decoder(Cow::Borrowed(&data), &preferred)
            .unwrap();
        let mut sink_dec = config(max_headers)
            .job()
            .animation_frame_decoder(Cow::Borrowed(&data), &preferred)
            .unwrap();

        for (idx, expected) in native_frames.iter().enumerate() {
            let owned = owned_dec.render_next_frame_owned(None).unwrap().unwrap();
            assert_eq!(owned.frame_index(), idx as u32, "{name} frame {idx}");
            assert_eq!(
                owned.pixels().to_contiguous_bytes().unwrap().as_ref(),
                expected.as_slice(),
                "{name} owned frame {idx} pixel mismatch"
            );

            let borrowed = borrowed_dec.render_next_frame(None).unwrap().unwrap();
            assert_eq!(borrowed.frame_index(), idx as u32, "{name} frame {idx}");
            assert_eq!(
                borrowed.pixels().to_contiguous_bytes().unwrap().as_ref(),
                expected.as_slice(),
                "{name} borrowed frame {idx} pixel mismatch"
            );

            let mut sink = CheckingSink::new(w as u32, h as u32, expected.clone());
            let out_info = sink_dec
                .render_next_frame_to_sink(None, &mut sink)
                .unwrap()
                .unwrap();
            assert!(sink.finished, "{name} sink frame {idx} not finished");
            assert_eq!(out_info.frame.unwrap().frame_index, idx as u32);
        }
        assert!(owned_dec.render_next_frame_owned(None).unwrap().is_none());
        assert!(borrowed_dec.render_next_frame(None).unwrap().is_none());
        assert!(
            sink_dec
                .render_next_frame_to_sink(None, &mut NoRows)
                .unwrap()
                .is_none()
        );

        // Verify `start_frame_index` skips early frames in O(1) memory while
        // preserving exact composited pixels for remaining frames.
        if native_frames.len() >= 3 {
            let start = 2u32;
            let mut skipped_dec = config(max_headers)
                .job()
                .with_start_frame_index(start)
                .animation_frame_decoder(Cow::Borrowed(&data), &preferred)
                .unwrap();
            for (idx, expected) in native_frames.iter().enumerate().skip(start as usize) {
                let frame = skipped_dec.render_next_frame_owned(None).unwrap().unwrap();
                assert_eq!(frame.frame_index(), idx as u32, "{name} skip frame {idx}");
                assert_eq!(
                    frame.pixels().to_contiguous_bytes().unwrap().as_ref(),
                    expected.as_slice(),
                    "{name} skip frame {idx} pixel mismatch"
                );
            }
            assert!(skipped_dec.render_next_frame_owned(None).unwrap().is_none());
        }
    }
}

#[test]
fn streaming_animation_passes_testkit_pulse_checkpoint_sweep() {
    use zencodec_testkit::pulse::{Case, Limits, check_checkpoints};

    let data = fixture();
    let mut saw_uninterrupted = false;
    let conf = check_checkpoints(
        Limits {
            checkpoints: 1024,
            trace_capacity: 16_384,
        },
        |pulse| -> Result<(), At<CodecError>> {
            let mut dec = config(HEADERS)
                .job()
                .animation_frame_decoder(Cow::Borrowed(&data), &[])?;
            let mut count = 0u32;
            while dec.render_next_frame_owned(Some(pulse))?.is_some() {
                count += 1;
            }
            assert_eq!(count, VISIBLE);
            Ok(())
        },
        |err| match err.error().category() {
            ErrorCategory::Stopped(reason) => Some(reason),
            _ => None,
        },
        |case, trace| {
            if case == Case::Uninterrupted {
                let root = trace.progress.as_ref().expect("progress snapshot");
                assert!(
                    root.completed >= u64::from(VISIBLE),
                    "expected at least {VISIBLE} completed units across streaming animation, got {}",
                    root.completed
                );
                saw_uninterrupted = true;
            }
            Ok(())
        },
    );
    assert!(
        conf.is_ok(),
        "streaming animation check_checkpoints failed: {conf:?}"
    );
    assert!(saw_uninterrupted);
}
