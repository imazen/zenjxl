//! Production qualification suite for native JPEG XL incremental decoding,
//! direct-sink output, borrowed `Pulse` cancellation, pure-Rust LCMS default +
//! pluggable `JxlCms`, F32 trailing-`hCdR` clamping parity, open-stream size-0
//! `jxlc` liveness, worker parity (1/4/8), and packet-paced HTTP delivery.
#![cfg(all(feature = "decode", feature = "encode", feature = "zencodec"))]

use std::borrow::Cow;
use std::io::Read as _;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use enough::{Stop, StopReason};
use zencodec::decode::{
    AnimationFrameDecoder as _, BatchMeta, Decode as _, DecodeJob as _, DecodePolicy,
    DecodeRowSink, DecoderConfig as _, Event, IncrementalDecode as _, Input, MetadataUpdate,
    OutputInfo, RowMetadata, RowStrip, SinkError, StepError, StripDimensions,
};
use zencodec::encode::{EncodeJob as _, Encoder as _, EncoderConfig as _, Fidelity};
use zencodec::errors::ErrorCategory;
use zencodec::how_far::{PlanError, Pulse, StopOnly};
use zencodec::{Orientation, OrientationHint, ResourceLimits, SharedPulse, ThreadingPolicy};
use zencodec_testkit as tk;
use zencodec_testkit::http::{Connection, HttpProfile, HttpVersion};
use zencodec_testkit::pulse as tk_pulse;
#[cfg(feature = "cms")]
use zenjxl::{JxlCms, JxlCmsResult, JxlCmsTransformer, JxlColorProfile};
use zenjxl::{JxlCodestreamLevel, JxlDecoderConfig, JxlEncoderConfig, JxlError};
#[cfg(feature = "cms")]
use zenpixels::{AlphaMode, ChannelOrder, ColorSpace, SampleLayout, SampleType};
use zenpixels::{PixelBuf, PixelFormat, PixelView, PixelViewMut};

fn decoder_resource(rel: &str) -> Vec<u8> {
    let base = std::env::var_os("ZENJXL_DECODER_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../zenjxl-decoder"));
    let path = base.join("zenjxl-decoder").join(rel);
    std::fs::read(&path).unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
}

fn wrap_box(ty: &[u8; 4], payload: &[u8], unsized_eof: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    let size = if unsized_eof {
        0u32
    } else {
        (payload.len() + 8) as u32
    };
    out.extend_from_slice(&size.to_be_bytes());
    out.extend_from_slice(ty);
    out.extend_from_slice(payload);
    out
}

fn jxl_container_header() -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"\0\0\0\x0cJXL \r\n\x87\n");
    out.extend_from_slice(&wrap_box(b"ftyp", b"jxl \0\0\0\0jxl ", false));
    out
}

fn encode_test_jxl(width: u32, height: u32, lossless: bool) -> Vec<u8> {
    let img = tk::TestImage::rgb8_gradient(width, height);
    let cfg = if lossless {
        JxlEncoderConfig::new().with_fidelity(Fidelity::Lossless)
    } else {
        JxlEncoderConfig::new().with_fidelity(Fidelity::butteraugli(1.5))
    };
    cfg.job().encode(img.as_slice()).unwrap().data().to_vec()
}

/// Non-idempotent direct-write sink with 64-byte padded stride and sentinel
/// padding bytes to verify zero-copy direct reconstruction and single-loan
/// lifecycle integrity.
struct DirectPaddedSink {
    began: usize,
    loans: usize,
    finishes: usize,
    width: u32,
    height: u32,
    stride: usize,
    row_bytes: usize,
    format: Option<PixelFormat>,
    buf: Vec<u8>,
    metadata: Option<RowMetadata>,
}

impl DirectPaddedSink {
    fn new() -> Self {
        Self {
            began: 0,
            loans: 0,
            finishes: 0,
            width: 0,
            height: 0,
            stride: 0,
            row_bytes: 0,
            format: None,
            buf: Vec::new(),
            metadata: None,
        }
    }

    fn packed_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.height as usize * self.row_bytes);
        for y in 0..self.height as usize {
            let start = y * self.stride;
            out.extend_from_slice(&self.buf[start..start + self.row_bytes]);
        }
        out
    }

    fn assert_padding_untouched(&self) {
        for y in 0..self.height as usize {
            let pad_start = y * self.stride + self.row_bytes;
            let pad_end = (y + 1) * self.stride;
            assert!(
                self.buf[pad_start..pad_end].iter().all(|&b| b == 0xA5),
                "padding bytes modified on row {y}"
            );
        }
    }
}

impl DecodeRowSink for DirectPaddedSink {
    fn prefers_direct_write(&self) -> bool {
        true
    }

    fn begin(&mut self, width: u32, height: u32, format: PixelFormat) -> Result<(), SinkError> {
        assert_eq!(self.began, 0, "begin called more than once");
        self.began += 1;
        self.width = width;
        self.height = height;
        self.row_bytes = width as usize * format.layout().bytes_per_pixel();
        // Force a 64-byte aligned stride strictly wider than row_bytes.
        self.stride = (self.row_bytes + 64) & !63;
        if self.stride <= self.row_bytes {
            self.stride += 64;
        }
        self.buf = vec![0xA5; height as usize * self.stride];
        self.format = Some(format);
        Ok(())
    }

    fn provide_next_buffer(
        &mut self,
        strip: RowStrip,
        format: &PixelFormat,
    ) -> Result<PixelViewMut<'_>, SinkError> {
        assert_eq!(self.loans, 0, "non-idempotent sink loaned more than once");
        assert_eq!(strip.y, 0);
        assert_eq!(strip.width, self.width);
        assert_eq!(strip.height, self.height);
        self.loans += 1;
        PixelViewMut::new(
            &mut self.buf,
            strip.width,
            strip.height,
            self.stride,
            format.clone(),
        )
        .map_err(|e| format!("PixelViewMut: {e}").into())
    }

    fn provide_buffer_with_metadata(
        &mut self,
        meta: BatchMeta,
        size: StripDimensions,
        format: &PixelFormat,
        metadata: &RowMetadata,
    ) -> Result<PixelViewMut<'_>, SinkError> {
        assert!(meta.is_final);
        self.metadata = Some(metadata.clone());
        self.provide_next_buffer(size.at_row(meta.y), format)
    }

    fn finish(&mut self) -> Result<(), SinkError> {
        assert_eq!(self.finishes, 0, "finish called more than once");
        self.finishes += 1;
        Ok(())
    }
}

/// Strip-bounded sink (`max_buffer_rows() == 4`) verifying direct-write sinks
/// with bounded row capacity fall back cleanly without requesting oversized loans.
struct StripBoundedSink {
    max_rows: u32,
    prefers_direct: bool,
    width: u32,
    height: u32,
    row_bytes: usize,
    buf: Vec<u8>,
    expected_y: u32,
    strips: usize,
    finished: bool,
}

impl StripBoundedSink {
    fn new(max_rows: u32, prefers_direct: bool) -> Self {
        Self {
            max_rows,
            prefers_direct,
            width: 0,
            height: 0,
            row_bytes: 0,
            buf: Vec::new(),
            expected_y: 0,
            strips: 0,
            finished: false,
        }
    }
}

impl DecodeRowSink for StripBoundedSink {
    fn prefers_direct_write(&self) -> bool {
        self.prefers_direct
    }

    fn max_buffer_rows(&self) -> NonZeroU32 {
        NonZeroU32::new(self.max_rows).unwrap()
    }

    fn begin(&mut self, width: u32, height: u32, format: PixelFormat) -> Result<(), SinkError> {
        self.width = width;
        self.height = height;
        self.row_bytes = width as usize * format.layout().bytes_per_pixel();
        self.buf = vec![0u8; height as usize * self.row_bytes];
        Ok(())
    }

    fn provide_next_buffer(
        &mut self,
        strip: RowStrip,
        format: &PixelFormat,
    ) -> Result<PixelViewMut<'_>, SinkError> {
        assert!(
            strip.height <= self.max_rows,
            "requested {} rows exceeding max_buffer_rows {}",
            strip.height,
            self.max_rows
        );
        assert_eq!(strip.y, self.expected_y);
        self.expected_y += strip.height;
        self.strips += 1;
        let start = strip.y as usize * self.row_bytes;
        let end = start + strip.height as usize * self.row_bytes;
        PixelViewMut::new(
            &mut self.buf[start..end],
            strip.width,
            strip.height,
            self.row_bytes,
            format.clone(),
        )
        .map_err(|e| format!("PixelViewMut: {e}").into())
    }

    fn finish(&mut self) -> Result<(), SinkError> {
        assert_eq!(self.expected_y, self.height);
        self.finished = true;
        Ok(())
    }
}

/// Forwarding sink (`prefers_direct_write() == false`) capturing `push_rows`
/// directly without borrowing via `provide_next_buffer`.
struct ForwardingSpySink {
    push_calls: usize,
    provide_calls: usize,
    bytes: Vec<u8>,
    format: Option<PixelFormat>,
    depth_claimed: bool,
    finished: bool,
}

impl ForwardingSpySink {
    fn new() -> Self {
        Self {
            push_calls: 0,
            provide_calls: 0,
            bytes: Vec::new(),
            format: None,
            depth_claimed: false,
            finished: false,
        }
    }
}

impl DecodeRowSink for ForwardingSpySink {
    fn begin(&mut self, _w: u32, _h: u32, format: PixelFormat) -> Result<(), SinkError> {
        self.format = Some(format);
        Ok(())
    }

    fn provide_next_buffer(
        &mut self,
        _strip: RowStrip,
        _format: &PixelFormat,
    ) -> Result<PixelViewMut<'_>, SinkError> {
        self.provide_calls += 1;
        Err("forwarding sink should receive push_rows directly".into())
    }

    fn push_rows(&mut self, meta: BatchMeta, rows: PixelView<'_>) -> Result<(), SinkError> {
        assert!(meta.is_final);
        self.push_calls += 1;
        self.depth_claimed |= rows.attached_claims().depth.is_some();
        for y in 0..rows.height() {
            self.bytes.extend_from_slice(rows.row(y));
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<(), SinkError> {
        self.finished = true;
        Ok(())
    }
}

/// Recording sink that collects final pixels and provisional pass counts.
struct RecordingSink {
    accepts_provisional: bool,
    prefers_direct: bool,
    began: usize,
    finished: bool,
    provisional_batches: usize,
    final_rows: u32,
    width: u32,
    height: u32,
    row_bytes: usize,
    format: Option<PixelFormat>,
    final_buf: Vec<u8>,
    pass_scratch: Option<PixelBuf>,
}

impl RecordingSink {
    fn new(accepts_provisional: bool, prefers_direct: bool) -> Self {
        Self {
            accepts_provisional,
            prefers_direct,
            began: 0,
            finished: false,
            provisional_batches: 0,
            final_rows: 0,
            width: 0,
            height: 0,
            row_bytes: 0,
            format: None,
            final_buf: Vec::new(),
            pass_scratch: None,
        }
    }
}

impl DecodeRowSink for RecordingSink {
    fn prefers_direct_write(&self) -> bool {
        self.prefers_direct
    }

    fn accepts_provisional(&self) -> bool {
        self.accepts_provisional
    }

    fn begin(&mut self, width: u32, height: u32, format: PixelFormat) -> Result<(), SinkError> {
        self.began += 1;
        self.width = width;
        self.height = height;
        self.row_bytes = width as usize * format.layout().bytes_per_pixel();
        self.final_buf = vec![0u8; height as usize * self.row_bytes];
        self.format = Some(format);
        Ok(())
    }

    fn provide_next_buffer(
        &mut self,
        strip: RowStrip,
        format: &PixelFormat,
    ) -> Result<PixelViewMut<'_>, SinkError> {
        assert_eq!(strip.y, self.final_rows);
        self.final_rows += strip.height;
        let start = strip.y as usize * self.row_bytes;
        let end = start + strip.height as usize * self.row_bytes;
        PixelViewMut::new(
            &mut self.final_buf[start..end],
            strip.width,
            strip.height,
            self.row_bytes,
            format.clone(),
        )
        .map_err(|e| format!("PixelViewMut: {e}").into())
    }

    fn provide_pass_buffer(
        &mut self,
        meta: BatchMeta,
        size: StripDimensions,
        format: &PixelFormat,
    ) -> Result<PixelViewMut<'_>, SinkError> {
        assert!(!meta.is_final);
        self.provisional_batches += 1;
        let buf = self
            .pass_scratch
            .insert(PixelBuf::new(size.width, size.height, format.clone())?);
        Ok(buf.as_view_mut())
    }

    fn finish(&mut self) -> Result<(), SinkError> {
        self.finished = true;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EventKind {
    HeaderReady,
    ColorReady,
    Updated,
    ProvisionalRows,
    FinalRows(u32),
    Done(u32, u32),
}

fn drive_incremental_chunks(
    dec: &mut zenjxl::JxlIncrementalDecoder,
    data: &[u8],
    chunk_size: usize,
    sink: &mut dyn DecodeRowSink,
    pulse: Option<&dyn Pulse>,
) -> Result<(OutputInfo, Vec<EventKind>), StepError<whereat::At<zencodec::CodecError>>> {
    let mut offset = 0usize;
    let mut available = chunk_size.min(data.len());
    let mut events = Vec::new();
    let max_steps = data.len() * 4 + 256;
    for _ in 0..max_steps {
        let input = if available == data.len() {
            Input::new(offset as u64, &data[offset..available]).with_total_len(data.len() as u64)
        } else {
            Input::new(offset as u64, &data[offset..available])
        };
        let p = dec.step(input, sink, pulse)?;
        offset += p.consumed;
        match p.event {
            Event::Need => {
                let req = dec.requested();
                assert!(!req.is_empty(), "Event::Need must populate requested()");
                let want = match req[0] {
                    zencodec::decode::InputRequest::AtLeast {
                        offset: req_off,
                        min_len,
                    } => (req_off as usize).saturating_add(min_len),
                    _ => available + chunk_size,
                };
                let next = (available + chunk_size).max(want).min(data.len());
                assert!(
                    next > available || available == data.len(),
                    "driver stalled at offset={offset} available={available}"
                );
                available = next;
            }
            Event::Metadata(MetadataUpdate::HeaderReady) => events.push(EventKind::HeaderReady),
            Event::Metadata(MetadataUpdate::ColorReady) => events.push(EventKind::ColorReady),
            Event::Metadata(MetadataUpdate::Updated) => events.push(EventKind::Updated),
            Event::Rows { meta, rows } => {
                if meta.is_final {
                    events.push(EventKind::FinalRows(rows));
                } else {
                    events.push(EventKind::ProvisionalRows);
                }
            }
            Event::Done(info) => {
                events.push(EventKind::Done(info.width, info.height));
                return Ok((info, events));
            }
            _ => {}
        }
    }
    panic!("incremental decode exceeded step budget");
}

fn drive_incremental_http(
    dec: &mut zenjxl::JxlIncrementalDecoder,
    data: &[u8],
    version: HttpVersion,
    sink: &mut dyn DecodeRowSink,
) -> (OutputInfo, Vec<EventKind>, Duration) {
    let profile = HttpProfile::new(
        version,
        Duration::from_millis(20),
        NonZeroU64::new(500_000).unwrap(),
    )
    .with_connection(Connection::Cold);
    let schedule = profile.schedule(&[data.len()]).unwrap();
    let mut virtual_clock = Duration::ZERO;
    let mut reader = schedule
        .reader(0, data, |deadline| {
            virtual_clock = deadline;
            Ok(())
        })
        .unwrap();

    let mut buf = Vec::new();
    let mut consumed_total = 0usize;
    let mut eof = false;
    let mut events = Vec::new();
    let mut tmp = [0u8; 4096];

    loop {
        let input = if eof {
            Input::new(consumed_total as u64, &buf)
                .with_total_len((consumed_total + buf.len()) as u64)
        } else {
            Input::new(consumed_total as u64, &buf)
        };
        let p = dec.step(input, sink, None).unwrap();
        if p.consumed > 0 {
            buf.drain(..p.consumed);
            consumed_total += p.consumed;
        }
        match p.event {
            Event::Need => {
                assert!(!eof, "requested more input after HTTP EOF");
                let n = reader.read(&mut tmp).unwrap();
                if n == 0 {
                    eof = true;
                } else {
                    buf.extend_from_slice(&tmp[..n]);
                }
            }
            Event::Metadata(MetadataUpdate::HeaderReady) => events.push(EventKind::HeaderReady),
            Event::Metadata(MetadataUpdate::ColorReady) => events.push(EventKind::ColorReady),
            Event::Metadata(MetadataUpdate::Updated) => events.push(EventKind::Updated),
            Event::Rows { meta, rows } => {
                if meta.is_final {
                    events.push(EventKind::FinalRows(rows));
                } else {
                    events.push(EventKind::ProvisionalRows);
                }
            }
            Event::Done(info) => {
                events.push(EventKind::Done(info.width, info.height));
                drop(reader);
                return (info, events, virtual_clock);
            }
            _ => {}
        }
    }
}

struct CountingStop {
    polls: AtomicUsize,
    trip_on: Option<usize>,
    reason: StopReason,
}

impl CountingStop {
    fn new(trip_on: Option<usize>, reason: StopReason) -> Self {
        Self {
            polls: AtomicUsize::new(0),
            trip_on,
            reason,
        }
    }

    fn count(&self) -> usize {
        self.polls.load(Ordering::SeqCst)
    }
}

impl Stop for CountingStop {
    fn check(&self) -> Result<(), StopReason> {
        let n = self.polls.fetch_add(1, Ordering::SeqCst);
        if self.trip_on.is_some_and(|t| n >= t) {
            Err(self.reason)
        } else {
            Ok(())
        }
    }
}

#[cfg(feature = "cms")]
struct CountingLcms {
    calls: Arc<AtomicUsize>,
}

#[cfg(feature = "cms")]
impl JxlCms for CountingLcms {
    fn initialize_transforms(
        &self,
        n: usize,
        max_pixels_per_transform: usize,
        input: JxlColorProfile,
        output: JxlColorProfile,
        intensity_target: f32,
    ) -> JxlCmsResult<(usize, Vec<Box<dyn JxlCmsTransformer + Send + Sync>>)> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        zenjxl::Lcms::new().initialize_transforms(
            n,
            max_pixels_per_transform,
            input,
            output,
            intensity_target,
        )
    }
}

// ── Gate 1: Direct-sink fast path, non-idempotent & strip-bounded sinks ──────

#[test]
fn direct_sink_fast_path_single_loan_and_orientation_applied() {
    let oriented = include_bytes!("fixtures/orientation5_transpose.jxl");
    let cases: &[(OrientationHint, Orientation)] = &[
        (OrientationHint::Preserve, Orientation::Identity),
        (OrientationHint::Correct, Orientation::Transpose),
        (
            OrientationHint::ExactTransform(Orientation::Rotate90),
            Orientation::Rotate90,
        ),
        (
            OrientationHint::CorrectAndTransform(Orientation::FlipH),
            Orientation::Transpose.then(Orientation::FlipH),
        ),
    ];

    for &(hint, expected_applied) in cases {
        let expected = JxlDecoderConfig::new()
            .job()
            .with_orientation(hint)
            .decoder(Cow::Borrowed(oriented.as_slice()), &[])
            .unwrap()
            .decode()
            .unwrap();
        let expected_bytes = expected
            .pixels()
            .to_contiguous_bytes()
            .unwrap()
            .into_owned();

        // 1. Direct-write padded sink on push_decoder
        let mut push_sink = DirectPaddedSink::new();
        let push_out = JxlDecoderConfig::new()
            .job()
            .with_orientation(hint)
            .push_decoder(Cow::Borrowed(oriented.as_slice()), &mut push_sink, &[])
            .unwrap();
        assert_eq!(push_out.orientation_applied, expected_applied);
        assert_eq!(
            (push_out.width, push_out.height),
            (expected.width(), expected.height())
        );
        assert_eq!(push_sink.began, 1);
        assert_eq!(push_sink.loans, 1);
        assert_eq!(push_sink.finishes, 1);
        push_sink.assert_padding_untouched();
        assert_eq!(push_sink.packed_bytes(), expected_bytes);

        // 2. Direct-write padded sink on complete-window JxlIncrementalDecoder
        let mut inc_sink = DirectPaddedSink::new();
        let mut inc = JxlDecoderConfig::new()
            .job()
            .with_orientation(hint)
            .incremental_decoder(&[]);
        let (inc_out, _) =
            drive_incremental_chunks(&mut inc, oriented, oriented.len(), &mut inc_sink, None)
                .unwrap();
        assert_eq!(inc_out.orientation_applied, expected_applied);
        assert_eq!(
            (inc_out.width, inc_out.height),
            (expected.width(), expected.height())
        );
        assert_eq!(inc_sink.began, 1);
        assert_eq!(inc_sink.loans, 1);
        assert_eq!(inc_sink.finishes, 1);
        inc_sink.assert_padding_untouched();
        assert_eq!(inc_sink.packed_bytes(), expected_bytes);
    }

    // 3. Strip-bounded direct sink (max_buffer_rows = 4) and forwarding sink
    let img_bytes = encode_test_jxl(40, 29, true);
    let expected = JxlDecoderConfig::new()
        .job()
        .decoder(Cow::Borrowed(&img_bytes), &[])
        .unwrap()
        .decode()
        .unwrap();
    let expected_bytes = expected
        .pixels()
        .to_contiguous_bytes()
        .unwrap()
        .into_owned();

    let mut strip_push = StripBoundedSink::new(4, true);
    JxlDecoderConfig::new()
        .job()
        .push_decoder(Cow::Borrowed(&img_bytes), &mut strip_push, &[])
        .unwrap();
    assert!(strip_push.finished);
    assert_eq!(strip_push.strips, 8);
    assert_eq!(strip_push.buf, expected_bytes);

    let mut strip_inc = StripBoundedSink::new(4, true);
    let mut inc = JxlDecoderConfig::new().job().incremental_decoder(&[]);
    drive_incremental_chunks(&mut inc, &img_bytes, img_bytes.len(), &mut strip_inc, None).unwrap();
    assert!(strip_inc.finished);
    assert_eq!(strip_inc.strips, 8);
    assert_eq!(strip_inc.buf, expected_bytes);

    let mut fwd = ForwardingSpySink::new();
    JxlDecoderConfig::new()
        .job()
        .push_decoder(Cow::Borrowed(&img_bytes), &mut fwd, &[])
        .unwrap();
    assert!(fwd.finished);
    assert_eq!(fwd.push_calls, 1);
    assert_eq!(fwd.provide_calls, 0);
    assert!(fwd.depth_claimed);
    assert_eq!(fwd.bytes, expected_bytes);
}

// ── Gate 2: Real in-step borrowed Pulse polling, responsiveness & testkit ────

#[test]
fn raw_non_fused_incremental_borrowed_pulse_polled_in_core_work() {
    let data = encode_test_jxl(256, 256, false);
    let expected = JxlDecoderConfig::new()
        .job()
        .decoder(Cow::Borrowed(&data), &[])
        .unwrap()
        .decode()
        .unwrap();
    let expected_bytes = expected
        .pixels()
        .to_contiguous_bytes()
        .unwrap()
        .into_owned();

    // 1. Live borrowed non-shareable Pulse is polled many times inside real
    //    native decode work (NOT masked by FusedIncrementalDecoder).
    let live_stop = CountingStop::new(None, StopReason::Cancelled);
    let live_pulse = StopOnly::borrowed(&live_stop);
    assert!(matches!(live_pulse.share(), Err(PlanError::NotShareable)));
    let mut inc = JxlDecoderConfig::new().job().incremental_decoder(&[]);
    let mut sink = RecordingSink::new(false, true);
    let (out, _) =
        drive_incremental_chunks(&mut inc, &data, data.len(), &mut sink, Some(&live_pulse))
            .unwrap();
    assert_eq!((out.width, out.height), (256, 256));
    assert_eq!(sink.final_buf, expected_bytes);
    assert!(
        live_stop.count() >= 5,
        "expected native core checkpoints beyond step entry/exit, saw only {}",
        live_stop.count()
    );

    // 2. Tripping mid-work preserves both Cancelled and TimedOut and enters
    //    terminal Failed state (next step returns StepError::Finished).
    for reason in [StopReason::Cancelled, StopReason::TimedOut] {
        let stop = CountingStop::new(Some(4), reason);
        let pulse = StopOnly::borrowed(&stop);
        let mut inc = JxlDecoderConfig::new().job().incremental_decoder(&[]);
        let mut sink = RecordingSink::new(false, true);
        let t0 = Instant::now();
        let err = drive_incremental_chunks(&mut inc, &data, data.len(), &mut sink, Some(&pulse))
            .unwrap_err();
        let elapsed = t0.elapsed();
        assert!(
            matches!(err, StepError::Cancelled(actual) if actual == reason),
            "expected StepError::Cancelled({reason:?}), got {err:?}"
        );
        assert!(
            elapsed < Duration::from_millis(50),
            "cancellation latency {elapsed:?} exceeded bound"
        );
        assert!(inc.take_details().is_none());
        // Raw decoder itself must enforce terminal state after cancellation.
        assert!(matches!(
            inc.step(Input::empty(), &mut sink, None),
            Err(StepError::Finished)
        ));
    }

    // 3. Retained job SharedPulse still cancels when per-step pulse is None.
    for reason in [StopReason::Cancelled, StopReason::TimedOut] {
        let retained = Arc::new(CountingStop::new(Some(3), reason));
        let mut inc = JxlDecoderConfig::new()
            .job()
            .with_pulse(SharedPulse::new(StopOnly::new(retained)))
            .incremental_decoder(&[]);
        let mut sink = RecordingSink::new(false, true);
        let err = drive_incremental_chunks(&mut inc, &data, 512, &mut sink, None).unwrap_err();
        assert!(
            matches!(err, StepError::Cancelled(actual) if actual == reason),
            "expected retained pulse {reason:?}, got {err:?}"
        );
    }
}

#[test]
fn zencodec_testkit_pulse_checkpoints_incremental_and_oneshot() {
    let data = encode_test_jxl(64, 64, true);
    let limits = tk_pulse::Limits {
        checkpoints: 2048,
        trace_capacity: 4096,
    };

    // 1. Raw native JxlIncrementalDecoder across every observed checkpoint
    tk_pulse::check_checkpoints(
        limits,
        |pulse| {
            let mut inc = JxlDecoderConfig::new()
                .job()
                .with_limits(ResourceLimits::none().with_threading(ThreadingPolicy::Sequential))
                .incremental_decoder(&[]);
            let mut sink = RecordingSink::new(false, true);
            drive_incremental_chunks(&mut inc, &data, 128, &mut sink, Some(pulse)).map(|_| ())
        },
        |err| match err {
            StepError::Cancelled(reason) => Some(*reason),
            _ => None,
        },
        |_case, _trace| Ok(()),
    )
    .unwrap();

    // 2. One-shot JxlDecoder::decode through SharedPulse and whereat CodecError
    tk_pulse::check_checkpoints(
        limits,
        |pulse| {
            let shared = pulse.share().expect("DiagnosticPulse is shareable");
            JxlDecoderConfig::new()
                .job()
                .with_limits(ResourceLimits::none().with_threading(ThreadingPolicy::Sequential))
                .with_pulse(shared)
                .decoder(Cow::Borrowed(&data), &[])
                .and_then(|d| d.decode())
                .map(|_| ())
        },
        |err| match err.error().category() {
            ErrorCategory::Stopped(reason) => Some(reason),
            _ => None,
        },
        |_case, _trace| Ok(()),
    )
    .unwrap();
}

// ── Parity & liveness regressions (F32 trailing hCdR + size-0 jxlc open stream)

#[test]
fn f32_sdr_container_trailing_hcdr_parity_and_streams_before_eof() {
    // High-contrast lossy SDR sRGB image produces F32 overshoot values outside [0, 1].
    let mut rgb = Vec::with_capacity(32 * 32 * 3);
    for y in 0..32u32 {
        for x in 0..32u32 {
            let v = if ((x / 2) + (y / 2)) % 2 == 0 {
                0u8
            } else {
                255u8
            };
            rgb.extend_from_slice(&[v, 255 - v, v]);
        }
    }
    let rgb_fmt = PixelFormat::RGB8_SRGB;
    let view = PixelView::new(&rgb, 32, 32, 32 * 3, &rgb_fmt).unwrap();
    let bare = JxlEncoderConfig::new()
        .with_fidelity(Fidelity::butteraugli(3.0))
        .job()
        .encoder()
        .unwrap()
        .encode(view)
        .unwrap()
        .data()
        .to_vec();

    // Bare single-frame codestream cannot emit confirmed final rows before EOF:
    // `streams_before_eof` must be `None` before HeaderReady and `Some(false)` after.
    {
        let mut inc = JxlDecoderConfig::new()
            .job()
            .incremental_decoder(&[PixelFormat::RGBF32_LINEAR]);
        assert_eq!(inc.streams_before_eof(), None);
        let mut sink = RecordingSink::new(false, true);
        let mut offset = 0usize;
        let mut available = 16usize.min(bare.len());
        let mut final_rows_seen_before_eof = false;
        let mut saw_header = false;
        loop {
            let input = if available == bare.len() {
                Input::new(offset as u64, &bare[offset..available])
                    .with_total_len(bare.len() as u64)
            } else {
                Input::new(offset as u64, &bare[offset..available])
            };
            let p = inc.step(input, &mut sink, None).unwrap();
            offset += p.consumed;
            match p.event {
                Event::Metadata(MetadataUpdate::HeaderReady) => {
                    saw_header = true;
                    assert_eq!(inc.streams_before_eof(), Some(false));
                }
                Event::Rows { meta, .. } if meta.is_final => {
                    if available < bare.len() {
                        final_rows_seen_before_eof = true;
                    }
                }
                Event::Need => {
                    available = (available + 37).min(bare.len());
                }
                Event::Done(_) => break,
                _ => {}
            }
        }
        assert!(saw_header);
        assert!(
            !final_rows_seen_before_eof,
            "bare single-frame codestream must not emit final rows before EOF"
        );
    }

    // Non-deferred container with trailing `brob` EXIF reports `None` after
    // HeaderReady (trailing-box presence is unknown at header time, never falsely
    // `Some(true)`), and actually emits final rows before EOF when trailing boxes follow.
    {
        let brob_exif = decoder_resource("tests/testdata/exif_brob_trailing_finite.jxl");
        let mut inc = JxlDecoderConfig::new().job().incremental_decoder(&[]);
        assert_eq!(inc.streams_before_eof(), None);
        let mut sink = RecordingSink::new(false, false);
        let mut offset = 0usize;
        let mut available = 7usize.min(brob_exif.len());
        let mut final_rows_before_eof = false;
        let mut saw_updated_after_final = false;
        let mut saw_final = false;
        loop {
            let input = if available == brob_exif.len() {
                Input::new(offset as u64, &brob_exif[offset..available])
                    .with_total_len(brob_exif.len() as u64)
            } else {
                Input::new(offset as u64, &brob_exif[offset..available])
            };
            let p = inc.step(input, &mut sink, None).unwrap();
            offset += p.consumed;
            match p.event {
                Event::Metadata(MetadataUpdate::HeaderReady) => {
                    assert_eq!(inc.streams_before_eof(), None);
                }
                Event::Rows { meta, .. } if meta.is_final => {
                    saw_final = true;
                    if available < brob_exif.len() {
                        final_rows_before_eof = true;
                    }
                }
                Event::Metadata(MetadataUpdate::Updated) if saw_final => {
                    saw_updated_after_final = true;
                }
                Event::Need => {
                    available = (available + 7).min(brob_exif.len());
                }
                Event::Done(_) => break,
                _ => {}
            }
        }
        assert!(
            final_rows_before_eof,
            "trailing-box container should emit confirmed final rows before trailing EXIF EOF"
        );
        assert!(saw_updated_after_final);
    }

    // 4-byte CLL-only hCdR box (MaxCLL = 1000, MaxFALL = 400).
    let hcdr_4 = [0x03u8, 0xE8, 0x01, 0x90];
    // Container WITHOUT hCdR (should clamp F32 SDR to [0, 1]) vs
    // container WITH unrecognized 12-byte hCdR followed by recognized 4-byte trailing hCdR
    // (must NOT clamp, matching whole-file decode byte-for-byte!).
    let mut container_no_hcdr = jxl_container_header();
    container_no_hcdr.extend_from_slice(&wrap_box(b"jxlc", &bare, false));

    let mut container_trailing_hcdr = jxl_container_header();
    container_trailing_hcdr.extend_from_slice(&wrap_box(b"jxlc", &bare, false));
    container_trailing_hcdr.extend_from_slice(&wrap_box(b"hCdR", &[0xEE; 12], false));
    container_trailing_hcdr.extend_from_slice(&wrap_box(b"hCdR", &hcdr_4, false));

    for (label, bytes, expect_cll) in [
        ("container_no_hcdr", &container_no_hcdr, None),
        (
            "container_trailing_hcdr",
            &container_trailing_hcdr,
            Some(zenpixels::ContentLightLevel::new(1000, 400)),
        ),
    ] {
        let oneshot = JxlDecoderConfig::new()
            .job()
            .decoder(Cow::Borrowed(bytes), &[PixelFormat::RGBF32_LINEAR])
            .unwrap()
            .decode()
            .unwrap();
        let expected_bytes = oneshot.pixels().to_contiguous_bytes().unwrap().into_owned();
        assert_eq!(
            oneshot.info().source_color.content_light_level,
            expect_cll,
            "{label}"
        );

        for chunk in [1usize, 37, bytes.len()] {
            let mut inc = JxlDecoderConfig::new()
                .job()
                .incremental_decoder(&[PixelFormat::RGBF32_LINEAR]);
            let mut sink = RecordingSink::new(false, true);
            let (_, events) =
                drive_incremental_chunks(&mut inc, bytes, chunk, &mut sink, None).unwrap();
            assert_eq!(
                inc.streams_before_eof(),
                Some(false),
                "{label} F32 SDR container must defer final emission for trailer hCdR"
            );
            assert_eq!(
                sink.final_buf, expected_bytes,
                "{label} chunk={chunk}: F32 sample bytes diverged from whole-file decode"
            );
            assert_eq!(
                inc.info().unwrap().source_color.content_light_level,
                expect_cll,
                "{label} chunk={chunk}"
            );
            if expect_cll.is_some() {
                assert!(
                    events.contains(&EventKind::Updated),
                    "{label} chunk={chunk} should emit Metadata(Updated) for trailing hCdR"
                );
            }
            let details = inc
                .take_details()
                .expect("details available once after Done");
            assert_eq!(details.info.source_color.content_light_level, expect_cll);
            assert!(details.source_encoding.is_some());
            assert!(inc.take_details().is_none());
        }
    }
}

#[test]
fn size_zero_jxlc_container_completes_on_open_stream_without_eof() {
    let bare = encode_test_jxl(32, 24, true);
    let mut file = jxl_container_header();
    file.extend_from_slice(&wrap_box(b"jxlc", &bare, true));

    let expected = JxlDecoderConfig::new()
        .job()
        .decoder(Cow::Borrowed(&file), &[])
        .unwrap()
        .decode()
        .unwrap()
        .pixels()
        .to_contiguous_bytes()
        .unwrap()
        .into_owned();

    // Feed bytes in chunks with total_len ALWAYS None (open stream, no EOF).
    let mut inc = JxlDecoderConfig::new().job().incremental_decoder(&[]);
    let mut sink = RecordingSink::new(false, false);
    let mut offset = 0usize;
    let mut available = 16usize.min(file.len());
    let mut done = false;

    for _ in 0..(file.len() * 2 + 64) {
        let input = Input::new(offset as u64, &file[offset..available]);
        let p = inc.step(input, &mut sink, None).unwrap();
        offset += p.consumed;
        match p.event {
            Event::Need => {
                assert!(
                    available < file.len(),
                    "size-0 jxlc stalled waiting for EOF on open stream at offset={offset}"
                );
                available = (available + 32).min(file.len());
            }
            Event::Done(_) => {
                done = true;
                break;
            }
            _ => {}
        }
    }
    assert!(done, "size-0 jxlc must reach Done without EOF");
    assert!(sink.finished);
    assert_eq!(sink.final_buf, expected);
}

// ── Gate 3: Default pure-Rust LCMS, pluggable JxlCms, CMYK display & raw ─────

#[cfg(feature = "cms")]
#[test]
fn cms_default_lcms_custom_provider_and_cmyk_display_and_raw() {
    let cmyk = decoder_resource("resources/test/conformance_test_images/cmyk_layers.jxl");

    // 1. Default config uses pure-Rust Lcms; matches explicit with_cms(Lcms) bit-for-bit
    //    and differs from without_cms() naive BlackChannelStage.
    let default_out = JxlDecoderConfig::new()
        .with_max_still_codestream_level(JxlCodestreamLevel::Level10)
        .job()
        .decoder(Cow::Borrowed(&cmyk), &[])
        .unwrap()
        .decode()
        .unwrap();
    let explicit_lcms = JxlDecoderConfig::new()
        .with_max_still_codestream_level(JxlCodestreamLevel::Level10)
        .with_cms(zenjxl::Lcms::new())
        .job()
        .decoder(Cow::Borrowed(&cmyk), &[])
        .unwrap()
        .decode()
        .unwrap();
    let no_cms = JxlDecoderConfig::new()
        .with_max_still_codestream_level(JxlCodestreamLevel::Level10)
        .without_cms()
        .job()
        .decoder(Cow::Borrowed(&cmyk), &[])
        .unwrap()
        .decode()
        .unwrap();

    let default_bytes = default_out
        .pixels()
        .to_contiguous_bytes()
        .unwrap()
        .into_owned();
    assert_eq!(
        default_bytes,
        explicit_lcms
            .pixels()
            .to_contiguous_bytes()
            .unwrap()
            .as_ref()
    );
    assert_ne!(
        default_bytes,
        no_cms.pixels().to_contiguous_bytes().unwrap().as_ref(),
        "default LCMS CMYK->sRGB must differ from naive no-CMS BlackChannelStage"
    );

    // 2. Pluggable custom JxlCms is invoked across decode, push_decoder, and
    //    chunked incremental decode, producing bit-exact pixels.
    let calls = Arc::new(AtomicUsize::new(0));
    let custom_cfg = JxlDecoderConfig::new()
        .with_max_still_codestream_level(JxlCodestreamLevel::Level10)
        .with_cms(CountingLcms {
            calls: calls.clone(),
        });

    let custom_dec = custom_cfg
        .clone()
        .job()
        .decoder(Cow::Borrowed(&cmyk), &[])
        .unwrap()
        .decode()
        .unwrap();
    assert!(calls.load(Ordering::SeqCst) >= 1);
    assert_eq!(
        custom_dec.pixels().to_contiguous_bytes().unwrap().as_ref(),
        default_bytes.as_slice()
    );

    let before_inc = calls.load(Ordering::SeqCst);
    let mut inc_sink = RecordingSink::new(false, true);
    let mut inc = custom_cfg.clone().job().incremental_decoder(&[]);
    drive_incremental_chunks(&mut inc, &cmyk, 4096, &mut inc_sink, None).unwrap();
    assert!(calls.load(Ordering::SeqCst) > before_inc);
    assert_eq!(inc_sink.final_buf, default_bytes);

    // 3. Explicit CmykInverted request outputs 4-channel CMYK with embedded CMYK ICC.
    let cmyk_fmt = PixelFormat::new_const(
        SampleLayout::new(SampleType::U8, ChannelOrder::CmykInverted),
        ColorSpace::cmyk(true, AlphaMode::None, None),
    );
    let raw_cmyk = JxlDecoderConfig::new()
        .with_max_still_codestream_level(JxlCodestreamLevel::Level10)
        .job()
        .decoder(Cow::Borrowed(&cmyk), std::slice::from_ref(&cmyk_fmt))
        .unwrap()
        .decode()
        .unwrap();
    assert_eq!(
        raw_cmyk.pixels().format().layout().order(),
        ChannelOrder::CmykInverted
    );
    let mut raw_inc_sink = RecordingSink::new(false, true);
    let mut raw_inc = JxlDecoderConfig::new()
        .with_max_still_codestream_level(JxlCodestreamLevel::Level10)
        .job()
        .incremental_decoder(std::slice::from_ref(&cmyk_fmt));
    drive_incremental_chunks(&mut raw_inc, &cmyk, 4096, &mut raw_inc_sink, None).unwrap();
    assert_eq!(
        raw_inc_sink.final_buf,
        raw_cmyk.pixels().to_contiguous_bytes().unwrap().as_ref()
    );

    // 4. Normal sRGB image invokes 0 CMS transforms.
    let srgb_calls = Arc::new(AtomicUsize::new(0));
    let srgb_jxl = encode_test_jxl(32, 32, true);
    let _ = JxlDecoderConfig::new()
        .with_cms(CountingLcms {
            calls: srgb_calls.clone(),
        })
        .job()
        .decoder(Cow::Borrowed(&srgb_jxl), &[])
        .unwrap()
        .decode()
        .unwrap();
    assert_eq!(srgb_calls.load(Ordering::SeqCst), 0);
}

// ── Gate 3: Formats, brob, progressive, animation, HTTP & 1/4/8 worker parity ─

#[test]
fn qualification_fixtures_parity_event_order_http_and_workers() {
    let progressive = decoder_resource("resources/test/progressive_ac.jxl");
    let squeeze = decoder_resource("resources/test/squeeze_empty_residual.jxl");
    let ooo_anim = decoder_resource("resources/test/ooo_jxlp_multiframe.jxl");
    let orient6 = decoder_resource("resources/test/orientation6_rotate_90_cw.jxl");
    let gray16 = decoder_resource("tests/testdata/rle-gradient/gray16.jxl");
    let brob_exif = decoder_resource("tests/testdata/exif_brob_trailing_finite.jxl");

    // 1. Progressive JXL: initial LF preview + AC passes for opted-in sinks,
    //    zero provisional flushes for non-opted-in sinks, exact final pixels
    //    across complete / chunked / HTTP, and reject_progressive gate.
    {
        let oneshot = JxlDecoderConfig::new()
            .job()
            .decoder(Cow::Borrowed(&progressive), &[])
            .unwrap()
            .decode()
            .unwrap();
        let expected = oneshot.pixels().to_contiguous_bytes().unwrap().into_owned();

        let mut prov_sink = RecordingSink::new(true, false);
        let mut inc = JxlDecoderConfig::new().job().incremental_decoder(&[]);
        let (_, events) =
            drive_incremental_chunks(&mut inc, &progressive, 8192, &mut prov_sink, None).unwrap();
        assert_eq!(prov_sink.final_buf, expected);
        assert!(
            prov_sink.provisional_batches >= 2,
            "progressive_ac.jxl should emit initial LF preview + AC provisional pass(es), got {}",
            prov_sink.provisional_batches
        );
        assert!(events.contains(&EventKind::ProvisionalRows));

        // Non-opted-in sink receives exact final pixels with zero provisional flushes.
        let mut no_prov_sink = RecordingSink::new(false, false);
        let mut inc = JxlDecoderConfig::new().job().incremental_decoder(&[]);
        let (_, no_prov_events) =
            drive_incremental_chunks(&mut inc, &progressive, 8192, &mut no_prov_sink, None)
                .unwrap();
        assert_eq!(no_prov_sink.final_buf, expected);
        assert_eq!(no_prov_sink.provisional_batches, 0);
        assert!(!no_prov_events.contains(&EventKind::ProvisionalRows));

        // Single-pass modular squeeze LF preview positive control (chunk 217):
        // bare single-frame codestream reports `streams_before_eof() == Some(false)`
        // (no confirmed final rows before EOF), while an opted-in sink still
        // receives an initial LF provisional pass strictly before EOF and
        // confirmed final rows only at EOF; non-opted-in receives 0 provisional flushes.
        let squeeze_oneshot = JxlDecoderConfig::new()
            .job()
            .decoder(Cow::Borrowed(&squeeze), &[])
            .unwrap()
            .decode()
            .unwrap();
        let squeeze_expected = squeeze_oneshot
            .pixels()
            .to_contiguous_bytes()
            .unwrap()
            .into_owned();
        let mut squeeze_prov = RecordingSink::new(true, false);
        let mut squeeze_inc = JxlDecoderConfig::new().job().incremental_decoder(&[]);
        let mut sq_offset = 0usize;
        let mut sq_avail = 217usize.min(squeeze.len());
        let mut sq_prov_before_eof = 0usize;
        let mut sq_final_before_eof = false;
        let mut sq_header_streams = None;
        loop {
            let input = if sq_avail == squeeze.len() {
                Input::new(sq_offset as u64, &squeeze[sq_offset..sq_avail])
                    .with_total_len(squeeze.len() as u64)
            } else {
                Input::new(sq_offset as u64, &squeeze[sq_offset..sq_avail])
            };
            let p = squeeze_inc.step(input, &mut squeeze_prov, None).unwrap();
            sq_offset += p.consumed;
            match p.event {
                Event::Metadata(MetadataUpdate::HeaderReady) => {
                    sq_header_streams = Some(squeeze_inc.streams_before_eof());
                }
                Event::Rows { meta, .. } => {
                    if meta.is_final {
                        if sq_avail < squeeze.len() {
                            sq_final_before_eof = true;
                        }
                    } else if sq_avail < squeeze.len() {
                        sq_prov_before_eof += 1;
                    }
                }
                Event::Need => {
                    sq_avail = (sq_avail + 217).min(squeeze.len());
                }
                Event::Done(_) => break,
                _ => {}
            }
        }
        assert_eq!(
            sq_header_streams,
            Some(Some(false)),
            "bare single-frame squeeze must report streams_before_eof == Some(false)"
        );
        assert!(
            sq_prov_before_eof >= 1,
            "squeeze_empty_residual.jxl should emit initial LF provisional pass before EOF"
        );
        assert!(
            !sq_final_before_eof,
            "bare single-frame squeeze must not emit confirmed final rows before EOF"
        );
        assert_eq!(squeeze_prov.final_buf, squeeze_expected);
        assert!(squeeze_prov.provisional_batches >= 1);

        let mut squeeze_plain = RecordingSink::new(false, false);
        let mut squeeze_inc = JxlDecoderConfig::new().job().incremental_decoder(&[]);
        let (_, sq_plain_events) =
            drive_incremental_chunks(&mut squeeze_inc, &squeeze, 217, &mut squeeze_plain, None)
                .unwrap();
        assert_eq!(squeeze_plain.final_buf, squeeze_expected);
        assert_eq!(squeeze_plain.provisional_batches, 0);
        assert!(!sq_plain_events.contains(&EventKind::ProvisionalRows));

        // Reject progressive policy must fail identically on incremental and one-shot.
        let mut reject_policy = DecodePolicy::none();
        reject_policy.allow_progressive = Some(false);
        let mut reject_inc = JxlDecoderConfig::new()
            .job()
            .try_with_policy(reject_policy)
            .unwrap()
            .incremental_decoder(&[]);
        let mut sink = RecordingSink::new(false, true);
        let err = drive_incremental_chunks(&mut reject_inc, &progressive, 4096, &mut sink, None)
            .unwrap_err();
        assert!(
            matches!(err, StepError::Codec(ref c) if matches!(zencodec::find_cause::<JxlError>(c), Some(JxlError::ProgressiveRejected))),
            "expected ProgressiveRejected, got {err:?}"
        );
    }

    // 2. Trailing brob-compressed EXIF arrives identically across complete, 7B chunks, and HTTP/3.
    {
        let oneshot = JxlDecoderConfig::new()
            .job()
            .decoder(Cow::Borrowed(&brob_exif), &[])
            .unwrap()
            .decode()
            .unwrap();
        let expected_exif = oneshot
            .info()
            .embedded_metadata
            .exif
            .clone()
            .expect("brob EXIF must be decoded");
        let expected_px = oneshot.pixels().to_contiguous_bytes().unwrap().into_owned();

        let mut complete_sink = RecordingSink::new(false, true);
        let mut complete_inc = JxlDecoderConfig::new().job().incremental_decoder(&[]);
        let (_, complete_events) = drive_incremental_chunks(
            &mut complete_inc,
            &brob_exif,
            brob_exif.len(),
            &mut complete_sink,
            None,
        )
        .unwrap();

        let mut chunk_sink = RecordingSink::new(false, true);
        let mut chunk_inc = JxlDecoderConfig::new().job().incremental_decoder(&[]);
        let (_, chunk_events) =
            drive_incremental_chunks(&mut chunk_inc, &brob_exif, 7, &mut chunk_sink, None).unwrap();

        assert_eq!(complete_sink.final_buf, expected_px);
        assert_eq!(chunk_sink.final_buf, expected_px);
        assert_eq!(
            complete_inc
                .info()
                .unwrap()
                .embedded_metadata
                .exif
                .as_deref(),
            Some(expected_exif.as_ref())
        );
        assert_eq!(
            chunk_inc.info().unwrap().embedded_metadata.exif.as_deref(),
            Some(expected_exif.as_ref())
        );
        assert_eq!(
            complete_events, chunk_events,
            "complete and chunked event order must be identical"
        );
        assert!(complete_events.contains(&EventKind::Updated));
    }

    // 3. Multi-fixture HTTP/1.1, HTTP/2, HTTP/3 + 1/4/8 worker exact pixel parity
    let cases: &[(&str, &[u8], JxlCodestreamLevel)] = &[
        ("progressive_ac", &progressive, JxlCodestreamLevel::Level5),
        ("ooo_jxlp_multiframe", &ooo_anim, JxlCodestreamLevel::Level5),
        ("orientation6", &orient6, JxlCodestreamLevel::Level5),
        ("gray16", &gray16, JxlCodestreamLevel::Level10),
        ("brob_exif", &brob_exif, JxlCodestreamLevel::Level5),
    ];

    for &(name, data, level) in cases {
        let cfg = JxlDecoderConfig::new().with_max_still_codestream_level(level);
        let baseline = cfg
            .clone()
            .job()
            .with_limits(ResourceLimits::none().with_threading(ThreadingPolicy::Sequential))
            .decoder(Cow::Borrowed(data), &[])
            .unwrap()
            .decode()
            .unwrap();
        let expected_bytes = baseline
            .pixels()
            .to_contiguous_bytes()
            .unwrap()
            .into_owned();
        let expected_fmt = baseline.pixels().format().clone();

        // Complete vs HTTP/1.1, HTTP/2, HTTP/3 exact parity & identical event order
        let mut comp_sink = RecordingSink::new(false, true);
        let mut comp_inc = cfg.clone().job().incremental_decoder(&[]);
        let (_, comp_events) =
            drive_incremental_chunks(&mut comp_inc, data, data.len(), &mut comp_sink, None)
                .unwrap();
        assert_eq!(comp_sink.final_buf, expected_bytes, "{name}: complete inc");
        assert_eq!(
            comp_sink.format.as_ref(),
            Some(&expected_fmt),
            "{name}: fmt"
        );

        for ver in [HttpVersion::Http1, HttpVersion::Http2, HttpVersion::Http3] {
            let mut http_sink = RecordingSink::new(false, true);
            let mut http_inc = cfg.clone().job().incremental_decoder(&[]);
            let (_, http_events, elapsed) =
                drive_incremental_http(&mut http_inc, data, ver, &mut http_sink);
            assert!(elapsed > Duration::ZERO);
            assert_eq!(http_sink.final_buf, expected_bytes, "{name}: {ver:?}");
            assert_eq!(http_events, comp_events, "{name}: {ver:?} event order");
        }

        // 1 / 4 / 8 worker exact pixel parity (both one-shot and incremental)
        for workers in [1usize, 4, 8] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(workers)
                .build()
                .unwrap();
            let (oneshot_px, inc_px) = pool.install(|| {
                let policy = if workers == 1 {
                    ThreadingPolicy::Sequential
                } else {
                    ThreadingPolicy::Parallel
                };
                let one = cfg
                    .clone()
                    .job()
                    .with_limits(ResourceLimits::none().with_threading(policy))
                    .decoder(Cow::Borrowed(data), &[])
                    .unwrap()
                    .decode()
                    .unwrap()
                    .pixels()
                    .to_contiguous_bytes()
                    .unwrap()
                    .into_owned();
                let mut sink = RecordingSink::new(false, true);
                let mut inc = cfg
                    .clone()
                    .job()
                    .with_limits(ResourceLimits::none().with_threading(policy))
                    .incremental_decoder(&[]);
                drive_incremental_chunks(&mut inc, data, 4096, &mut sink, None).unwrap();
                (one, sink.final_buf)
            });
            assert_eq!(oneshot_px, expected_bytes, "{name}: oneshot {workers}w");
            assert_eq!(inc_px, expected_bytes, "{name}: inc {workers}w");
        }
    }

    // 4. Animation orientation hint respected (Preserve vs Correct vs ExactTransform)
    let anim_oriented = include_bytes!("fixtures/orientation5_transpose.jxl");
    for (hint, expected_dims, expected_orient) in [
        (
            OrientationHint::Preserve,
            (100, 256),
            Orientation::Transpose,
        ),
        (OrientationHint::Correct, (256, 100), Orientation::Identity),
        (
            OrientationHint::ExactTransform(Orientation::Rotate90),
            (256, 100),
            Orientation::Identity,
        ),
    ] {
        let still = JxlDecoderConfig::new()
            .job()
            .with_orientation(hint)
            .decoder(Cow::Borrowed(anim_oriented.as_slice()), &[])
            .unwrap()
            .decode()
            .unwrap();
        let mut anim = JxlDecoderConfig::new()
            .job()
            .with_orientation(hint)
            .animation_frame_decoder(Cow::Borrowed(anim_oriented.as_slice()), &[])
            .unwrap();
        assert_eq!((anim.info().width, anim.info().height), expected_dims);
        assert_eq!(anim.info().orientation, expected_orient);
        let frame = anim.render_next_frame_owned(None).unwrap().unwrap();
        assert_eq!(
            (frame.pixels().width(), frame.pixels().height()),
            expected_dims
        );
        assert_eq!(
            frame.pixels().to_contiguous_bytes().unwrap().as_ref(),
            still.pixels().to_contiguous_bytes().unwrap().as_ref()
        );
    }

    // 5. Pixel format selection parity across RGB/RGBA/BGRA/Gray/GrayA x U8/U16/F32
    let rgb_jxl = encode_test_jxl(23, 19, true);
    for fmt in [
        PixelFormat::RGB8_SRGB,
        PixelFormat::RGBA8_SRGB,
        PixelFormat::BGRA8_SRGB,
        PixelFormat::RGB16_SRGB,
        PixelFormat::RGBA16_SRGB,
        PixelFormat::RGBF32_LINEAR,
        PixelFormat::RGBAF32_LINEAR,
    ] {
        let expected = JxlDecoderConfig::new()
            .job()
            .decoder(Cow::Borrowed(&rgb_jxl), std::slice::from_ref(&fmt))
            .unwrap()
            .decode()
            .unwrap();
        let mut sink = RecordingSink::new(false, true);
        let mut inc = JxlDecoderConfig::new()
            .job()
            .incremental_decoder(std::slice::from_ref(&fmt));
        drive_incremental_chunks(&mut inc, &rgb_jxl, 64, &mut sink, None).unwrap();
        assert_eq!(
            sink.final_buf,
            expected.pixels().to_contiguous_bytes().unwrap().as_ref(),
            "format parity failed for {fmt:?}"
        );
    }

    // Gray / GrayAlpha U8/U16/F32 on native grayscale image
    let gray_data = vec![120u8; 16 * 12];
    let gray_fmt = PixelFormat::GRAY8_SRGB;
    let gray_view = PixelView::new(&gray_data, 16, 12, 16, &gray_fmt).unwrap();
    let gray_jxl = JxlEncoderConfig::new()
        .with_fidelity(Fidelity::Lossless)
        .job()
        .encoder()
        .unwrap()
        .encode(gray_view)
        .unwrap()
        .data()
        .to_vec();
    for fmt in [
        PixelFormat::GRAY8_SRGB,
        PixelFormat::GRAYA8_SRGB,
        PixelFormat::GRAY16_SRGB,
        PixelFormat::GRAYF32_LINEAR,
    ] {
        let expected = JxlDecoderConfig::new()
            .job()
            .decoder(Cow::Borrowed(&gray_jxl), std::slice::from_ref(&fmt))
            .unwrap()
            .decode()
            .unwrap();
        let mut sink = RecordingSink::new(false, true);
        let mut inc = JxlDecoderConfig::new()
            .job()
            .incremental_decoder(std::slice::from_ref(&fmt));
        drive_incremental_chunks(&mut inc, &gray_jxl, 32, &mut sink, None).unwrap();
        assert_eq!(
            sink.final_buf,
            expected.pixels().to_contiguous_bytes().unwrap().as_ref(),
            "gray format parity failed for {fmt:?}"
        );
    }
}

#[test]
fn level5_still_replay_gain_map_reconstruct_and_animation_sink_regressions() {
    use zencodec::errors::CategorizedError as _;
    use zencodec::gainmap::GainMapRender;
    use zenjxl::{GainMapBundle, append_gain_map_box};

    // 1. Level-10 still job receiving an animated JXL must replay the buffered
    //    header prefix under Level-5 conformance and match one-shot `decode()`
    //    byte-for-byte across complete and chunked delivery.
    {
        let anim_jxl = decoder_resource("resources/test/ooo_jxlp_multiframe.jxl");
        let cfg =
            JxlDecoderConfig::new().with_max_still_codestream_level(JxlCodestreamLevel::Level10);
        let oneshot = cfg
            .clone()
            .job()
            .decoder(Cow::Borrowed(&anim_jxl), &[])
            .unwrap()
            .decode()
            .unwrap();
        let expected = oneshot.pixels().to_contiguous_bytes().unwrap().into_owned();

        for chunk in [13usize, 64, anim_jxl.len()] {
            let mut inc = cfg.clone().job().incremental_decoder(&[]);
            let mut sink = RecordingSink::new(false, true);
            let (out_info, _) =
                drive_incremental_chunks(&mut inc, &anim_jxl, chunk, &mut sink, None).unwrap();
            assert_eq!(
                (out_info.width, out_info.height),
                (oneshot.width(), oneshot.height()),
                "Level-10->5 replay chunk={chunk}"
            );
            assert_eq!(
                sink.final_buf, expected,
                "Level-10->5 replay chunk={chunk} pixels diverged"
            );
        }
    }

    // 2. Incremental GainMapRender::Components and deferred GainMapRender::ReconstructHdr
    //    (with Preserve and Correct orientation on an oriented base + trailing `jhgm` box).
    {
        let base_oriented = include_bytes!("fixtures/orientation5_transpose.jxl");
        let gain_map_codestream = encode_test_jxl(16, 16, true);
        let mut params = zenmeta::gainmap::IsoGainMapRecord::default();
        params.alternate_hdr_headroom = 1.0;
        for ch in &mut params.channels {
            ch.max = 1.0;
        }
        let metadata = zenmeta::gainmap::serialize_iso21496_fmt(
            &params,
            zenmeta::gainmap::Iso21496Format::JxlJhgm,
        )
        .unwrap();
        let bundle = GainMapBundle {
            metadata,
            color_encoding: None,
            alt_icc_compressed: None,
            gain_map_codestream,
        };
        let jhgm_jxl =
            append_gain_map_box(base_oriented, &bundle.serialize()).expect("append jhgm box");

        // 2a. Components: base pixels + decoded gain map extras match one-shot.
        let comp_oneshot = JxlDecoderConfig::new()
            .job()
            .with_gain_map_render(GainMapRender::Components)
            .decoder(Cow::Borrowed(&jhgm_jxl), &[])
            .unwrap()
            .decode()
            .unwrap();
        let mut comp_inc = JxlDecoderConfig::new()
            .job()
            .with_gain_map_render(GainMapRender::Components)
            .incremental_decoder(&[]);
        assert!(comp_inc.take_details().is_none());
        let mut comp_sink = RecordingSink::new(false, false);
        drive_incremental_chunks(&mut comp_inc, &jhgm_jxl, 97, &mut comp_sink, None).unwrap();
        assert_eq!(
            comp_sink.final_buf,
            comp_oneshot
                .pixels()
                .to_contiguous_bytes()
                .unwrap()
                .as_ref()
        );
        let details = comp_inc.take_details().expect("details after Done");
        assert!(
            details
                .extensions
                .get::<zencodec::gainmap::GainMapSource>()
                .is_some()
        );
        assert!(
            details
                .extensions
                .get::<zencodec::decode::DecodedGainMap>()
                .is_some()
        );
        assert!(comp_inc.take_details().is_none(), "details taken once");

        // 2b. ReconstructHdr (when `reconstruct-hdr` enabled): deferred until trailing
        //     `jhgm`, reports `streams_before_eof() == Some(false)`, matches one-shot
        //     under both Preserve and Correct orientation.
        #[cfg(feature = "reconstruct-hdr")]
        for hint in [OrientationHint::Preserve, OrientationHint::Correct] {
            let hdr_oneshot = JxlDecoderConfig::new()
                .job()
                .with_orientation(hint)
                .with_gain_map_render(GainMapRender::ReconstructHdr {
                    target_headroom: Some(1.0),
                })
                .decoder(Cow::Borrowed(&jhgm_jxl), &[])
                .unwrap()
                .decode()
                .unwrap();
            let mut hdr_inc = JxlDecoderConfig::new()
                .job()
                .with_orientation(hint)
                .with_gain_map_render(GainMapRender::ReconstructHdr {
                    target_headroom: Some(1.0),
                })
                .incremental_decoder(&[]);
            let mut hdr_sink = RecordingSink::new(false, true);
            let (out_info, events) =
                drive_incremental_chunks(&mut hdr_inc, &jhgm_jxl, 113, &mut hdr_sink, None)
                    .unwrap();
            assert_eq!(
                hdr_inc.streams_before_eof(),
                Some(false),
                "ReconstructHdr must defer final rows for trailing jhgm ({hint:?})"
            );
            assert!(events.contains(&EventKind::Updated));
            assert_eq!(
                (out_info.width, out_info.height),
                (hdr_oneshot.width(), hdr_oneshot.height())
            );
            assert_eq!(
                hdr_sink.final_buf,
                hdr_oneshot.pixels().to_contiguous_bytes().unwrap().as_ref(),
                "ReconstructHdr incremental diverged from one-shot ({hint:?})"
            );
            assert_eq!(
                hdr_inc.info().unwrap().source_color.content_light_level,
                hdr_oneshot.info().source_color.content_light_level
            );
        }
    }

    // 3. Animation `render_next_frame_to_sink` with OrientationHint::Correct and
    //    borrowed non-shareable `Pulse` (live parity + pre-cancelled TimedOut).
    {
        let oriented = include_bytes!("fixtures/orientation5_transpose.jxl");
        let mut owned_anim = JxlDecoderConfig::new()
            .job()
            .with_orientation(OrientationHint::Correct)
            .animation_frame_decoder(Cow::Borrowed(oriented.as_slice()), &[])
            .unwrap();
        let expected = owned_anim
            .render_next_frame_owned(None)
            .unwrap()
            .unwrap()
            .pixels()
            .to_contiguous_bytes()
            .unwrap()
            .into_owned();

        let mut sink_anim = JxlDecoderConfig::new()
            .job()
            .with_orientation(OrientationHint::Correct)
            .animation_frame_decoder(Cow::Borrowed(oriented.as_slice()), &[])
            .unwrap();
        let live_stop = CountingStop::new(None, StopReason::Cancelled);
        let live_pulse = StopOnly::borrowed(&live_stop);
        let mut sink = RecordingSink::new(false, true);
        let frame_info = sink_anim
            .render_next_frame_to_sink(Some(&live_pulse), &mut sink)
            .unwrap()
            .expect("frame 0");
        assert_eq!((frame_info.width, frame_info.height), (256, 100));
        assert_eq!(sink.final_buf, expected);
        assert!(sink.finished);
        assert!(
            sink_anim
                .render_next_frame_to_sink(Some(&live_pulse), &mut RecordingSink::new(false, true))
                .unwrap()
                .is_none()
        );

        let mut timed_anim = JxlDecoderConfig::new()
            .job()
            .animation_frame_decoder(Cow::Borrowed(oriented.as_slice()), &[])
            .unwrap();
        let timed_stop = CountingStop::new(Some(1), StopReason::TimedOut);
        let timed_pulse = StopOnly::borrowed(&timed_stop);
        let err = timed_anim
            .render_next_frame_to_sink(Some(&timed_pulse), &mut RecordingSink::new(false, true))
            .unwrap_err();
        assert_eq!(
            err.error().category(),
            ErrorCategory::Stopped(StopReason::TimedOut)
        );
    }

    // 4. `without_cms()` opt-out on sRGB and `JxlError::Cancelled(TimedOut)` category.
    {
        let srgb = encode_test_jxl(16, 16, true);
        let out = JxlDecoderConfig::new()
            .without_cms()
            .job()
            .decoder(Cow::Borrowed(&srgb), &[])
            .unwrap()
            .decode()
            .unwrap();
        assert_eq!((out.width(), out.height()), (16, 16));
        assert_eq!(
            JxlError::Cancelled(StopReason::TimedOut).category(),
            ErrorCategory::Stopped(StopReason::TimedOut)
        );
    }
}

/// Qualifies opt-in `how-far` decode progress across `DecodeJob::decode`,
/// `DecodeJob::push_decoder`, `JxlIncrementalDecoder`, and
/// `JxlAnimationFrameDecoder`:
/// - One-shot `decode` and `push_decoder` plan clean `header`/`decode`/`finalize`
///   stages through `zencodec_testkit::pulse::check_checkpoints` with real
///   per-group-pass units, zero `Abandoned` phases, zero diagnostic incidents,
///   and exact `Cancelled`/`TimedOut` preservation at every checkpoint.
/// - `JxlIncrementalDecoder` reports real milestones + real decoded group passes
///   (both via retained `with_pulse` and borrowed `step(..., Some(&pulse))`),
///   never counts raw byte arrival alone before decoding completes a header/group,
///   and preserves caller phase ownership without repeated `split()`.
/// - `NoPulse`/`StopOnly` (`may_report() == false`) triggers zero `advance`/`split`
///   calls while retaining cancellation.
/// - `JxlAnimationFrameDecoder` reports real decoded group-pass units via both
///   retained `with_pulse` and borrowed per-call `Pulse`.
#[test]
fn opt_in_how_far_decode_progress_across_decode_push_incremental_and_animation() {
    use std::sync::atomic::AtomicU64;
    use zencodec::how_far::{Execution, PhaseSpec, PlanError, Report, SharedPulse, Total};
    use zencodec_testkit::pulse::{Case, Limits, check_checkpoints};

    struct SpyPulse {
        units: AtomicU64,
        splits: AtomicUsize,
        totals: AtomicUsize,
        polls: AtomicUsize,
        may_report: bool,
    }

    impl SpyPulse {
        fn new(may_report: bool) -> Self {
            Self {
                units: AtomicU64::new(0),
                splits: AtomicUsize::new(0),
                totals: AtomicUsize::new(0),
                polls: AtomicUsize::new(0),
                may_report,
            }
        }
    }

    impl Stop for SpyPulse {
        fn check(&self) -> Result<(), StopReason> {
            self.polls.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    impl Report for SpyPulse {
        fn advance(&self, completed: u64) {
            self.units.fetch_add(completed, Ordering::Relaxed);
        }
        fn may_report(&self) -> bool {
            self.may_report
        }
    }

    impl Pulse for SpyPulse {
        fn split(
            &self,
            execution: Execution,
            parts: &[PhaseSpec<'_>],
        ) -> Result<Vec<zencodec::how_far::Child<'_>>, PlanError> {
            self.splits.fetch_add(1, Ordering::Relaxed);
            zencodec::NoPulse.split(execution, parts)
        }
        fn set_total(&self, _total: Total) -> Result<(), PlanError> {
            self.totals.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    let bike = decoder_resource("resources/test/bike_web_q85.jxl");
    let prog = decoder_resource("resources/test/progressive_ac.jxl");
    let anim = decoder_resource("resources/test/ooo_jxlp_multiframe.jxl");
    // Compact 300x300 (2x2 = 4 groups) JXL keeps the exhaustive per-checkpoint
    // `check_checkpoints` sweep fast in debug/CI while exercising multi-group
    // decode work and every header/decode/finalize stage transition.
    let multi_group_300 = encode_test_jxl(300, 300, false);

    // 1. One-shot `decode()` and `push_decoder()` through `check_checkpoints`:
    //    real staged tree (`header`, `decode`, `finalize`) + real group units +
    //    zero incidents/abandoned phases across every stop checkpoint.
    for use_push in [false, true] {
        let mut saw_uninterrupted_stages = false;
        let conf = check_checkpoints(
            Limits {
                checkpoints: 1024,
                trace_capacity: 16_384,
            },
            |pulse| -> Result<(), zencodec::At<zencodec::CodecError>> {
                let shared = pulse.share().expect("DiagnosticPulse is shareable");
                let job = JxlDecoderConfig::new()
                    .job()
                    .with_limits(ResourceLimits::none().with_threading(ThreadingPolicy::Sequential))
                    .with_pulse(shared);
                if use_push {
                    let mut sink = RecordingSink::new(false, true);
                    job.push_decoder(
                        Cow::Borrowed(&multi_group_300),
                        &mut sink,
                        &[PixelFormat::RGB8_SRGB],
                    )?;
                } else {
                    job.decoder(Cow::Borrowed(&multi_group_300), &[PixelFormat::RGB8_SRGB])?
                        .decode()?;
                }
                Ok(())
            },
            |err| match err.error().category() {
                ErrorCategory::Stopped(reason) => Some(reason),
                _ => None,
            },
            |case, trace| {
                if case == Case::Uninterrupted {
                    let root = trace.progress.as_ref().expect("progress snapshot");
                    assert_eq!(
                        root.children.len(),
                        3,
                        "expected [header, decode, finalize] stages (push={use_push})"
                    );
                    assert_eq!(root.children[0].name, "header");
                    assert_eq!(root.children[0].completed, 1);
                    assert_eq!(root.children[1].name, "decode");
                    assert!(
                        root.children[1].completed >= 4,
                        "expected real decoded group passes in decode stage, got {}",
                        root.children[1].completed
                    );
                    assert_eq!(root.children[2].name, "finalize");
                    assert_eq!(root.children[2].completed, 1);
                    saw_uninterrupted_stages = true;
                }
                Ok(())
            },
        );
        assert!(
            conf.is_ok(),
            "check_checkpoints failed (push={use_push}): {conf:?}"
        );
        assert!(saw_uninterrupted_stages);
    }

    // 2. Non-reporting Pulse (`may_report() == false`) on `decode()` and `push_decoder()`:
    //    zero `advance`, zero `split`, zero `set_total`, while still polling `Stop`.
    for use_push in [false, true] {
        let spy = Arc::new(SpyPulse::new(false));
        let job = JxlDecoderConfig::new()
            .job()
            .with_pulse(SharedPulse::new(spy.clone()));
        if use_push {
            let mut sink = RecordingSink::new(false, true);
            job.push_decoder(Cow::Borrowed(&bike), &mut sink, &[PixelFormat::RGB8_SRGB])
                .unwrap();
        } else {
            job.decoder(Cow::Borrowed(&bike), &[PixelFormat::RGB8_SRGB])
                .unwrap()
                .decode()
                .unwrap();
        }
        assert_eq!(spy.units.load(Ordering::Relaxed), 0);
        assert_eq!(spy.splits.load(Ordering::Relaxed), 0);
        assert_eq!(spy.totals.load(Ordering::Relaxed), 0);
        assert!(spy.polls.load(Ordering::Relaxed) >= 2);
    }

    // 3. `JxlIncrementalDecoder` chunked progressive decode:
    //    - Byte arrival before header/group completion advances 0 units.
    //    - Real group passes advance monotonically mid-stream.
    //    - Both retained `with_pulse(shared)` + `None` AND borrowed `Some(&pulse)`
    //      never call `split()` across `step()` calls and reach exact total.
    for via_retained in [true, false] {
        let spy = Arc::new(SpyPulse::new(true));
        let mut job = JxlDecoderConfig::new()
            .job()
            .with_limits(ResourceLimits::none().with_threading(ThreadingPolicy::Sequential));
        if via_retained {
            job = job.with_pulse(SharedPulse::new(spy.clone()));
        }
        let mut dec = job.incremental_decoder(&[PixelFormat::RGB8_SRGB]);
        let mut sink = RecordingSink::new(false, true);
        let mut pos = 0usize;
        let mut saw_zero_progress_byte_chunk = false;
        let mut saw_mid_progress = false;
        let mut history = Vec::new();
        loop {
            let end = (pos + 4096).min(prog.len());
            let input = Input::new(pos as u64, &prog[pos..end]).with_total_len(prog.len() as u64);
            let before = spy.units.load(Ordering::Relaxed);
            let step_pulse: Option<&dyn Pulse> = if via_retained {
                None
            } else {
                Some(spy.as_ref())
            };
            let prog_res = dec.step(input, &mut sink, step_pulse).unwrap();
            let after = spy.units.load(Ordering::Relaxed);
            assert!(after >= before, "progress must be monotone");
            pos += prog_res.consumed;
            if prog_res.consumed > 0 && after == before && before > 0 {
                saw_zero_progress_byte_chunk = true;
            }
            if after > 1 {
                history.push(after);
            }
            if matches!(prog_res.event, Event::Done(_)) {
                break;
            }
        }
        let total_reported = spy.units.load(Ordering::Relaxed);
        if history.iter().any(|&u| u > 1 && u < total_reported) {
            saw_mid_progress = true;
        }
        assert!(
            total_reported > 20,
            "progressive_ac must report header + many group passes + finalize (via_retained={via_retained}), got {total_reported}"
        );
        assert!(
            saw_zero_progress_byte_chunk,
            "byte-arrival chunks without completed groups must report 0 (via_retained={via_retained})"
        );
        assert!(
            saw_mid_progress,
            "expected monotonic mid-stream progress before completion (via_retained={via_retained})"
        );
        assert_eq!(
            spy.splits.load(Ordering::Relaxed),
            0,
            "incremental step() must not split caller pulse across steps"
        );
        assert_eq!(
            spy.totals.load(Ordering::Relaxed),
            1,
            "incremental frame total must be declared once"
        );
    }

    // 4. `JxlIncrementalDecoder` through `check_checkpoints` (borrowed `&dyn Pulse`
    //    across 16 KiB chunks): zero incidents, zero abandoned phases, real completed units.
    {
        let mut saw_progress = false;
        let conf = check_checkpoints(
            Limits {
                checkpoints: 1024,
                trace_capacity: 16_384,
            },
            |pulse| -> Result<(), StepError<zencodec::At<zencodec::CodecError>>> {
                let mut dec = JxlDecoderConfig::new()
                    .job()
                    .with_limits(ResourceLimits::none().with_threading(ThreadingPolicy::Sequential))
                    .incremental_decoder(&[PixelFormat::RGB8_SRGB]);
                let mut sink = RecordingSink::new(false, true);
                let mut pos = 0usize;
                loop {
                    let end = (pos + 2048).min(multi_group_300.len());
                    let input = Input::new(pos as u64, &multi_group_300[pos..end])
                        .with_total_len(multi_group_300.len() as u64);
                    let p = dec.step(input, &mut sink, Some(pulse))?;
                    pos += p.consumed;
                    if matches!(p.event, Event::Done(_)) {
                        return Ok(());
                    }
                }
            },
            |err| match err {
                StepError::Cancelled(reason) => Some(*reason),
                StepError::Codec(ce) => match ce.error().category() {
                    ErrorCategory::Stopped(reason) => Some(reason),
                    _ => None,
                },
                _ => None,
            },
            |case, trace| {
                if case == Case::Uninterrupted {
                    let root = trace.progress.as_ref().expect("progress snapshot");
                    assert!(
                        root.completed >= 6,
                        "expected header + group passes + finalize in incremental trace, got {}",
                        root.completed
                    );
                    saw_progress = true;
                }
                Ok(())
            },
        );
        assert!(
            conf.is_ok(),
            "incremental check_checkpoints failed: {conf:?}"
        );
        assert!(saw_progress);
    }

    // 5. `JxlAnimationFrameDecoder`: real group-pass units via both retained
    //    `with_pulse` and borrowed per-call `Pulse`, zero splits.
    for via_retained in [true, false] {
        let spy = Arc::new(SpyPulse::new(true));
        let mut job = JxlDecoderConfig::new().job();
        if via_retained {
            job = job.with_pulse(SharedPulse::new(spy.clone()));
        }
        let mut dec = job
            .animation_frame_decoder(Cow::Borrowed(&anim), &[PixelFormat::RGB8_SRGB])
            .unwrap();
        let mut frame_count = 0usize;
        loop {
            let step_pulse: Option<&dyn Pulse> = if via_retained {
                None
            } else {
                Some(spy.as_ref())
            };
            match dec.render_next_frame_owned(step_pulse).unwrap() {
                Some(_) => frame_count += 1,
                None => break,
            }
        }
        assert!(frame_count >= 2);
        assert!(
            spy.units.load(Ordering::Relaxed) >= frame_count as u64,
            "animation decode must report real decoded frame/group work (via_retained={via_retained})"
        );
        assert_eq!(spy.splits.load(Ordering::Relaxed), 0);
    }
}

#[cfg(feature = "threads")]
#[test]
fn multithreaded_batched_streaming_parity_progress_and_preview_split() {
    use std::sync::atomic::AtomicU64;
    use zencodec::how_far::{self, Execution, PhaseSpec, PlanError, Report, Total};

    struct CountingPulse {
        units: AtomicU64,
        splits: AtomicUsize,
        totals: AtomicUsize,
        last_total: AtomicU64,
    }

    impl Stop for CountingPulse {
        fn check(&self) -> Result<(), StopReason> {
            Ok(())
        }
    }

    impl Report for CountingPulse {
        fn advance(&self, delta: u64) {
            self.units.fetch_add(delta, Ordering::AcqRel);
        }
        fn may_report(&self) -> bool {
            true
        }
    }

    impl Pulse for CountingPulse {
        fn split(
            &self,
            _: Execution,
            _: &[PhaseSpec<'_>],
        ) -> Result<Vec<how_far::Child<'_>>, PlanError> {
            self.splits.fetch_add(1, Ordering::AcqRel);
            Err(PlanError::Unsupported)
        }
        fn set_total(&self, total: Total) -> Result<(), PlanError> {
            self.totals.fetch_add(1, Ordering::AcqRel);
            let n = match total {
                Total::Exact(n) | Total::Estimated(n) => n,
                _ => 0,
            };
            self.last_total.store(n, Ordering::Release);
            Ok(())
        }
    }

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();

    // Bordered multi-group VarDCT (35 groups) + borderless multi-group Inline Modular (6 groups).
    for fixture in [
        "resources/test/cafe_web_q80.jxl",
        "resources/test/green_queen_modular_e3.jxl",
    ] {
        let bytes = decoder_resource(fixture);
        let expected = JxlDecoderConfig::new()
            .job()
            .with_limits(ResourceLimits::none().with_threading(ThreadingPolicy::Sequential))
            .decoder(Cow::Borrowed(&bytes), &[])
            .unwrap()
            .decode()
            .unwrap()
            .pixels()
            .to_contiguous_bytes()
            .unwrap()
            .into_owned();

        // 1. Plain sink (accepts_provisional == false): enables batched parallel
        //    streaming, emits 0 provisional batches, reports exact progress units,
        //    and matches sequential one-shot pixels bit-for-bit.
        pool.install(|| {
            let pulse = CountingPulse {
                units: AtomicU64::new(0),
                splits: AtomicUsize::new(0),
                totals: AtomicUsize::new(0),
                last_total: AtomicU64::new(0),
            };
            let mut sink = RecordingSink::new(false, true);
            let mut inc = JxlDecoderConfig::new()
                .job()
                .with_limits(ResourceLimits::none().with_threading(ThreadingPolicy::Parallel))
                .incremental_decoder(&[]);
            let mut pos = 0usize;
            let mut saw_mid_batch_progress = false;
            loop {
                let end = (pos + 4096).min(bytes.len());
                let input = if end == bytes.len() {
                    Input::new(pos as u64, &bytes[pos..end]).with_total_len(bytes.len() as u64)
                } else {
                    Input::new(pos as u64, &bytes[pos..end])
                };
                let p = inc.step(input, &mut sink, Some(&pulse)).unwrap();
                pos += p.consumed;
                let total = pulse.last_total.load(Ordering::Acquire);
                let done = pulse.units.load(Ordering::Acquire);
                if total > 0 && done > 1 && done < total.saturating_sub(1) {
                    saw_mid_batch_progress = true;
                }
                if matches!(p.event, Event::Done(_)) {
                    break;
                }
            }
            let total = pulse.last_total.load(Ordering::Acquire);
            assert!(
                saw_mid_batch_progress,
                "{fixture}: expected real partial parallel batch progress before Done"
            );
            assert_eq!(pulse.units.load(Ordering::Acquire), total);
            assert_eq!(pulse.totals.load(Ordering::Acquire), 1);
            assert_eq!(pulse.splits.load(Ordering::Acquire), 0);
            assert_eq!(sink.provisional_batches, 0);
            assert_eq!(sink.final_buf, expected, "{fixture}: pixel parity mismatch");
        });

        // 2. Provisional sink (accepts_provisional == true): keeps batched parallel
        //    streaming disabled so flush_pixels previews succeed without error and
        //    deliver exact final pixels.
        pool.install(|| {
            let mut sink = RecordingSink::new(true, false);
            let mut inc = JxlDecoderConfig::new()
                .job()
                .with_limits(ResourceLimits::none().with_threading(ThreadingPolicy::Parallel))
                .incremental_decoder(&[]);
            let _ = drive_incremental_chunks(&mut inc, &bytes, 4096, &mut sink, None).unwrap();
            assert_eq!(
                sink.final_buf, expected,
                "{fixture}: provisional sink final pixel parity mismatch"
            );
        });
    }
}
