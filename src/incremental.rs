//! Native incremental (sans-I/O) JPEG XL decoder backed directly by
//! [`jxl::api::low_level::JxlDecoderInner`].
//!
//! Shares admission rules, format selection, color management, orientation
//! handling, metadata policy, container box parsing (`Exif`, `xml `, `brob`,
//! `jhgm`, `hCdR`), and gain-map handling with the one-shot [`crate::JxlDecoder`]
//! and [`crate::JxlDecodeJob::push_decoder`] entry points. When a complete-window
//! input targets a direct-write sink with compatible single-slab storage and
//! authoritative sample policy, pixels decode straight into the sink buffer
//! without an intermediate raster allocation or copy.

extern crate std;

use alloc::boxed::Box;
use alloc::string::ToString;
use alloc::sync::Arc;
use alloc::vec::Vec;

use enough::Stop;
use jxl::api::{
    GainMapBundle, JxlBitstreamInput, JxlCodestreamLevel, JxlDecoderOptions, JxlOutputBuffer,
    ProcessingResult, StreamingMode, low_level::JxlDecoderInner,
};
use zencodec::decode::{
    BatchMeta, DecodeDetails, DecodePolicy, DecodeRowSink, Event, IncrementalDecode, Input,
    InputRequest, MetadataUpdate, OutputInfo, Progress, RowMetadata, StepError, StripDimensions,
};
use zencodec::gainmap::GainMapRender;
use zencodec::{ImageInfo, Orientation, OrientationHint, ResourceLimits};
use zenpixels::{ByteStorageMut, PixelFormat, PixelStorage, PixelView};

#[cfg(feature = "reconstruct-hdr")]
use crate::codec::decoding::reconstruct_hdr_base;
use crate::codec::decoding::{
    JxlDecodeJob, apply_gain_map_presence, attach_gain_map_extras, policy_to_parallel,
};
use crate::decode::{
    CmsProvider, CodestreamAdmission, DecodedHeaderMeta, HeaderAdmission, JxlLimits, adopt_pixels,
    alloc_pixel_storage, clamp_f32_buf, clamp_f32_strided, configure_inner_header,
    direct_output_buffer_compatible, hdr_metadata_from_raw, limit_error, map_err,
    measure_integer_depth, still_output_orientation,
};
use crate::error::JxlError;

type At<E> = whereat::At<E>;

/// Adapter exposing a caller-offered input slice (plus optional Level 10 ->
/// Level 5 header replay tail) to [`jxl::api::low_level::JxlDecoderInner`] with explicit
/// EOF signaling.
struct StreamSliceInput<'a> {
    prefix: &'a [u8],
    prefix_pos: usize,
    slice: &'a [u8],
    slice_pos: usize,
    eof: bool,
}

impl<'a> StreamSliceInput<'a> {
    fn new(prefix: &'a [u8], slice: &'a [u8], eof: bool) -> Self {
        Self {
            prefix,
            prefix_pos: 0,
            slice,
            slice_pos: 0,
            eof,
        }
    }

    fn prefix_consumed(&self) -> usize {
        self.prefix_pos
    }

    fn slice_consumed(&self) -> usize {
        self.slice_pos
    }
}

impl JxlBitstreamInput for StreamSliceInput<'_> {
    fn is_eof(&self) -> bool {
        self.eof
    }

    fn available_bytes(&mut self) -> jxl::api::Result<usize> {
        Ok((self.prefix.len() - self.prefix_pos).saturating_add(self.slice.len() - self.slice_pos))
    }

    fn read(&mut self, bufs: &mut [&mut [u8]]) -> jxl::api::Result<usize> {
        let mut total = 0;
        for buf in bufs {
            let mut dst: &mut [u8] = buf;
            if !dst.is_empty() && self.prefix_pos < self.prefix.len() {
                let avail = &self.prefix[self.prefix_pos..];
                let n = dst.len().min(avail.len());
                dst[..n].copy_from_slice(&avail[..n]);
                self.prefix_pos += n;
                total += n;
                dst = &mut dst[n..];
            }
            if !dst.is_empty() && self.slice_pos < self.slice.len() {
                let avail = &self.slice[self.slice_pos..];
                let n = dst.len().min(avail.len());
                dst[..n].copy_from_slice(&avail[..n]);
                self.slice_pos += n;
                total += n;
            }
            if self.prefix_pos == self.prefix.len() && self.slice_pos == self.slice.len() {
                break;
            }
        }
        Ok(total)
    }

    fn skip(&mut self, mut bytes: usize) -> jxl::api::Result<usize> {
        let mut skipped = 0;
        if bytes > 0 && self.prefix_pos < self.prefix.len() {
            let n = bytes.min(self.prefix.len() - self.prefix_pos);
            self.prefix_pos += n;
            bytes -= n;
            skipped += n;
        }
        if bytes > 0 && self.slice_pos < self.slice.len() {
            let n = bytes.min(self.slice.len() - self.slice_pos);
            self.slice_pos += n;
            skipped += n;
        }
        Ok(skipped)
    }
}

/// Native incremental (sans-I/O) JPEG XL decoder.
///
/// Created via [`JxlDecodeJob::incremental_decoder`] or
/// [`zencodec::decode::DecodeJob::dyn_incremental_decoder`]. Processes bytes as
/// they arrive without whole-file buffering, supports borrowed per-step
/// [`zencodec::Pulse`] cancellation alongside the retained job pulse, emits
/// provisional progressive passes when the sink opts in via
/// [`DecodeRowSink::accepts_provisional`], and writes directly into compatible
/// direct-write sinks without an extra raster copy.
pub struct JxlIncrementalDecoder {
    // Configuration captured from `JxlDecodeJob`.
    limits: Option<ResourceLimits>,
    native_limits: Option<JxlLimits>,
    policy: DecodePolicy,
    pulse: Option<zencodec::SharedPulse>,
    stop_arc: Option<Arc<dyn Stop>>,
    max_still_codestream_level: JxlCodestreamLevel,
    preferred: Vec<PixelFormat>,
    extract_gain_map: bool,
    gain_map_render: GainMapRender,
    orientation: OrientationHint,
    cms: CmsProvider,
    adjust_orientation: bool,
    extra_orientation: Orientation,
    reconstruct_in_stored_order: bool,
    alloc_pref: zencodec::resources::AllocPreference,
    parallel: Option<bool>,
    reject_progressive: bool,

    // Native core and stream position.
    core: Option<JxlDecoderInner>,
    cursor: u64,
    need: [InputRequest; 1],
    has_need: bool,

    // Bounded header prefix retained ONLY when `Level10` is active so an
    // animated still can be replayed under Level 5 conformance.
    header_replay_buf: Vec<u8>,
    replay_tail: Vec<u8>,
    replay_tail_pos: usize,

    // Container / trailer state sourced directly from the native box parser.
    is_container: bool,
    defer_pixels_for_trailer: bool,
    streams_before_eof: Option<bool>,
    hcdr: Option<Vec<u8>>,

    // Decoded state.
    state: State,
    meta: Option<DecodedHeaderMeta>,
    image_info: Option<ImageInfo>,
    output_width: u32,
    output_height: u32,
    output_spec: Option<PixelFormat>,
    orientation_applied: Orientation,
    began: bool,
    accepts_provisional: bool,
    flushed_initial_lf: bool,
    flushed_passes: usize,
    emitted_provisional_passes: u16,
    pixel_storage: Option<PixelStorage>,
    deferred_storage: Option<PixelStorage>,
    exif: Option<Vec<u8>>,
    xmp: Option<Vec<u8>>,
    gain_map: Option<GainMapBundle>,
    trailer_complete: bool,
    reported_header: bool,
    declared_frame_total: bool,
    reported_done: bool,
    details: Option<DecodeDetails>,
}

#[derive(Debug)]
enum State {
    Header,
    EmitColorReady,
    FrameHeader,
    Pixels,
    Trailer,
    EmitUpdated,
    Finish,
    Done(OutputInfo),
    Failed,
}

impl JxlIncrementalDecoder {
    pub(crate) fn new(job: JxlDecodeJob, preferred: &[PixelFormat]) -> Self {
        let native_limits = JxlDecodeJob::to_native_limits(&job.limits);
        let parallel = policy_to_parallel(&job.limits);
        let alloc_pref = job
            .limits
            .as_ref()
            .map(|l| l.prefer_fallible_allocations)
            .unwrap_or_default();
        let stop_arc = job.pulse.clone().map(|p| Arc::new(p) as Arc<dyn Stop>);
        let reject_progressive = !job.policy.resolve_progressive(true);
        let adjust_orientation = JxlDecodeJob::decoder_adjust_orientation(job.orientation);
        let extra_orientation = JxlDecodeJob::extra_orientation(job.orientation);
        let reconstruct_in_stored_order = cfg!(feature = "reconstruct-hdr")
            && matches!(job.gain_map_render, GainMapRender::ReconstructHdr { .. });

        Self {
            limits: job.limits,
            native_limits,
            policy: job.policy,
            pulse: job.pulse,
            stop_arc,
            max_still_codestream_level: job.max_still_codestream_level,
            preferred: preferred.to_vec(),
            extract_gain_map: job.extract_gain_map,
            gain_map_render: job.gain_map_render,
            orientation: job.orientation,
            cms: job.cms,
            adjust_orientation,
            extra_orientation,
            reconstruct_in_stored_order,
            alloc_pref,
            parallel,
            reject_progressive,
            core: None,
            cursor: 0,
            need: [InputRequest::at_least(0, 1)],
            has_need: false,
            header_replay_buf: Vec::new(),
            replay_tail: Vec::new(),
            replay_tail_pos: 0,
            is_container: false,
            defer_pixels_for_trailer: reconstruct_in_stored_order,
            streams_before_eof: None,
            hcdr: None,
            state: State::Header,
            meta: None,
            image_info: None,
            output_width: 0,
            output_height: 0,
            output_spec: None,
            orientation_applied: Orientation::Identity,
            began: false,
            accepts_provisional: false,
            flushed_initial_lf: false,
            flushed_passes: 0,
            emitted_provisional_passes: 0,
            pixel_storage: None,
            deferred_storage: None,
            exif: None,
            xmp: None,
            gain_map: None,
            trailer_complete: false,
            reported_header: false,
            declared_frame_total: false,
            reported_done: false,
            details: None,
        }
    }

    fn fail<T>(
        &mut self,
        err: StepError<At<zencodec::CodecError>>,
    ) -> Result<T, StepError<At<zencodec::CodecError>>> {
        self.state = State::Failed;
        self.has_need = false;
        self.core = None;
        self.pixel_storage = None;
        self.deferred_storage = None;
        self.header_replay_buf = Vec::new();
        self.replay_tail = Vec::new();
        self.details = None;
        Err(err)
    }

    fn fail_jxl<T>(&mut self, err: At<JxlError>) -> Result<T, StepError<At<zencodec::CodecError>>> {
        if let JxlError::Cancelled(reason) = *err.error() {
            return self.fail(StepError::Cancelled(reason));
        }
        self.fail(StepError::Codec(zencodec::CodecError::of(err)))
    }

    fn fail_native<T>(
        &mut self,
        err: At<jxl::api::Error>,
    ) -> Result<T, StepError<At<zencodec::CodecError>>> {
        if let Some(reason) = err.error().stop_reason() {
            return self.fail(StepError::Cancelled(reason));
        }
        self.fail(StepError::Codec(zencodec::CodecError::of(
            err.map_error(map_err),
        )))
    }

    fn check_stops(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), StepError<At<zencodec::CodecError>>> {
        if let Some(job_pulse) = &self.pulse
            && let Err(reason) = job_pulse.check()
        {
            return self.fail(StepError::Cancelled(reason));
        }
        if let Some(step_pulse) = pulse
            && let Err(reason) = step_pulse.check()
        {
            return self.fail(StepError::Cancelled(reason));
        }
        Ok(())
    }

    fn check_input_limits(
        &mut self,
        input: &Input<'_>,
    ) -> Result<(), StepError<At<zencodec::CodecError>>> {
        if let Some(limits) = &self.limits {
            if let Some(total) = input.total_len
                && let Err(e) = limits.check_input_size(total)
            {
                return self.fail_jxl(limit_error(e));
            }
            if let Err(e) = limits.check_input_size(input.end()) {
                return self.fail_jxl(limit_error(e));
            }
        }
        Ok(())
    }

    fn make_options(
        &self,
        level: JxlCodestreamLevel,
        known_len: Option<u64>,
        step_stop: Option<&dyn Stop>,
    ) -> Result<JxlDecoderOptions, At<JxlError>> {
        let mut options = JxlDecoderOptions::default()
            .with_adjust_orientation(self.adjust_orientation && !self.reconstruct_in_stored_order)
            .with_reject_progressive(self.reject_progressive);
        self.cms.apply(&mut options);
        if let Some(p) = self.parallel {
            options = options.with_parallel(p);
        }
        let admission = HeaderAdmission {
            mode: CodestreamAdmission::Still(level),
            limits: self.limits.as_ref(),
            orientation: self.orientation,
        };
        admission.configure_stream(&mut options, known_len, step_stop)?;
        Ok(options)
    }

    fn ensure_core(
        &mut self,
        known_len: Option<u64>,
        step_stop: Option<&dyn Stop>,
    ) -> Result<(), StepError<At<zencodec::CodecError>>> {
        if self.core.is_none() {
            match self.make_options(self.max_still_codestream_level, known_len, step_stop) {
                Ok(options) => self.core = Some(JxlDecoderInner::new(options)),
                Err(err) => return self.fail_jxl(err),
            }
        }
        Ok(())
    }

    fn set_need_more(
        &mut self,
        input: &Input<'_>,
        consumed_from_input: usize,
        _size_hint: usize,
    ) -> Progress {
        // Native `NeedsMoreInput { size_hint }` in `Pixels` can report the sum
        // of all remaining frame sections (potentially the rest of the file).
        // Forwarding that as a hard `InputRequest::AtLeast { min_len }` stalls
        // streaming drivers until the whole frame arrives, defeating
        // packet-paced overlap and progressive pass delivery. The native parser
        // buffers partial boxes/sections internally, so requesting one byte
        // past any unconsumed tail lets drivers feed each arriving packet while
        // guaranteeing forward progress.
        let unconsumed = if input
            .offset
            .checked_add(consumed_from_input as u64)
            .is_some_and(|end| end == self.cursor)
        {
            input.bytes.len().saturating_sub(consumed_from_input)
        } else {
            0
        };
        let mut min_len = unconsumed.saturating_add(1);
        if let Some(total) = input.total_len {
            let remaining = total.saturating_sub(self.cursor);
            let max_possible = usize::try_from(remaining).unwrap_or(usize::MAX);
            min_len = min_len.min(max_possible).max(1);
        }
        self.need = [InputRequest::at_least(self.cursor, min_len)];
        self.has_need = true;
        Progress::need(consumed_from_input)
    }

    fn report_pulse<'a>(
        retained: Option<&'a zencodec::SharedPulse>,
        step: Option<&'a dyn zencodec::Pulse>,
    ) -> Option<&'a dyn zencodec::Pulse> {
        step.or_else(|| retained.map(|p| p as &dyn zencodec::Pulse))
            .filter(|p| zencodec::how_far::Report::may_report(*p))
    }

    fn process_core(
        core: &mut JxlDecoderInner,
        stream: &mut StreamSliceInput<'_>,
        buffers: Option<&mut [JxlOutputBuffer<'_>]>,
        retained: Option<&zencodec::SharedPulse>,
        step: Option<&dyn zencodec::Pulse>,
    ) -> jxl::api::Result<ProcessingResult<(), ()>> {
        match (retained, step) {
            (Some(ret), Some(p)) => {
                let combined = zencodec::how_far::WithStop::borrowed(p, ret);
                core.process_with_pulse(stream, buffers, &combined)
            }
            (Some(ret), None) => core.process_with_pulse(stream, buffers, ret),
            (None, Some(p)) => core.process_with_pulse(stream, buffers, p),
            (None, None) => core.process(stream, buffers),
        }
    }

    fn flush_core(
        core: &mut JxlDecoderInner,
        buffers: &mut [JxlOutputBuffer<'_>],
        retained: Option<&zencodec::SharedPulse>,
        step: Option<&dyn zencodec::Pulse>,
    ) -> jxl::api::Result<bool> {
        match (retained, step) {
            (Some(ret), Some(p)) => {
                let combined = zencodec::how_far::WithStop::borrowed(p, ret);
                core.flush_pixels_with_pulse(buffers, &combined)
            }
            (Some(ret), None) => core.flush_pixels_with_pulse(buffers, ret),
            (None, Some(p)) => core.flush_pixels_with_pulse(buffers, p),
            (None, None) => core.flush_pixels(buffers),
        }
    }

    fn consume_replay_prefix(&mut self, n: usize) {
        if n > 0 {
            self.replay_tail_pos += n;
            if self.replay_tail_pos >= self.replay_tail.len() {
                self.replay_tail.clear();
                self.replay_tail_pos = 0;
            }
        }
    }

    fn harvest_core_metadata(&mut self) {
        if let Some(core) = self.core.as_mut() {
            if let Some(exif) = core.take_exif() {
                self.exif = Some(exif);
            }
            if let Some(xmp) = core.take_xmp() {
                self.xmp = Some(xmp);
            }
            if let Some(gm) = core.take_gain_map() {
                self.gain_map = Some(gm);
            }
            if self.hcdr.is_none()
                && let Some(hcdr) = core.take_hcdr()
            {
                self.hcdr = Some(hcdr);
            }
        }
    }

    fn current_hdr(&self, meta: &DecodedHeaderMeta) -> zenpixels::HdrMetadata {
        hdr_metadata_from_raw(self.hcdr.as_deref(), meta.intensity_target)
    }

    fn build_row_metadata(&self, meta: &DecodedHeaderMeta) -> RowMetadata {
        let hdr = self.current_hdr(meta);
        let mut row_meta = RowMetadata::default();
        if meta.origin != zenpixels::ColorOrigin::assumed() {
            row_meta.origin = Some(meta.origin.clone());
        }
        row_meta.hdr = hdr;
        row_meta
    }

    fn current_image_info(&self, meta: &DecodedHeaderMeta) -> ImageInfo {
        let hdr = self.current_hdr(meta);
        let jxl_info = meta.to_jxl_info(hdr, self.exif.clone(), self.xmp.clone());
        let mut info = JxlDecodeJob::jxl_info_to_image_info(&jxl_info);
        info = apply_gain_map_presence(
            info,
            self.gain_map.as_ref(),
            self.trailer_complete || !self.is_container,
        );
        if !self.reconstruct_in_stored_order {
            info = JxlDecodeJob::report_probe_for_hint(info, self.orientation);
        } else if !matches!(self.orientation, OrientationHint::Preserve) {
            let applied = still_output_orientation(self.orientation, meta.intrinsic_orientation);
            let (ow, oh) = applied.output_dimensions(info.width, info.height);
            info.width = ow;
            info.height = oh;
            info = info.with_orientation(Orientation::Identity);
        }
        JxlDecodeJob::apply_policy(info, &self.policy)
    }

    fn replay_animated_still_at_level5(
        &mut self,
        known_len: Option<u64>,
        pulse: Option<&dyn zencodec::Pulse>,
        step_stop: Option<&dyn Stop>,
    ) -> Result<(), StepError<At<zencodec::CodecError>>> {
        let options = match self.make_options(JxlCodestreamLevel::Level5, known_len, step_stop) {
            Ok(opts) => opts,
            Err(err) => return self.fail_jxl(err),
        };
        let mut strict = JxlDecoderInner::new(options);
        let mut replay = StreamSliceInput::new(&[], &self.header_replay_buf, false);
        match Self::process_core(&mut strict, &mut replay, None, self.pulse.as_ref(), pulse) {
            Ok(ProcessingResult::Complete { .. }) => {
                let used = replay.slice_consumed();
                if used < self.header_replay_buf.len() {
                    self.replay_tail = self.header_replay_buf[used..].to_vec();
                    self.replay_tail_pos = 0;
                }
                self.core = Some(strict);
                Ok(())
            }
            Ok(ProcessingResult::NeedsMoreInput { .. }) => self.fail_jxl(whereat::at!(
                JxlError::UnexpectedEof("JXL: insufficient data for Level 5 header replay".into())
            )),
            Err(err) => self.fail_native(err),
        }
    }

    fn handle_header(
        &mut self,
        input: Input<'_>,
        pulse: Option<&dyn zencodec::Pulse>,
        step_stop: Option<&dyn Stop>,
    ) -> Result<Progress, StepError<At<zencodec::CodecError>>> {
        self.ensure_core(input.total_len, step_stop)?;
        if input.offset != self.cursor {
            self.need = [InputRequest::at_least(self.cursor, 1)];
            self.has_need = true;
            return Ok(Progress::need(0));
        }
        if input.bytes.is_empty() && !input.reaches_end() {
            return Ok(self.set_need_more(&input, 0, 1));
        }

        let mut stream = StreamSliceInput::new(&[], input.bytes, input.reaches_end());
        let res = {
            let core = self.core.as_mut().expect("core initialized");
            Self::process_core(core, &mut stream, None, self.pulse.as_ref(), pulse)
        };
        let consumed = stream.slice_consumed();
        if consumed > 0 {
            let taken = &input.bytes[..consumed];
            self.cursor += consumed as u64;
            if self.max_still_codestream_level == JxlCodestreamLevel::Level10 {
                if self.header_replay_buf.try_reserve(taken.len()).is_err() {
                    return self.fail_jxl(whereat::at!(JxlError::OutOfMemory(
                        "allocating Level 10 header replay buffer".into()
                    )));
                }
                self.header_replay_buf.extend_from_slice(taken);
            }
        }

        match res {
            Ok(ProcessingResult::Complete { .. }) => {
                // Animated input decoded as a still must obey Level 5 even when
                // Level 10 was opted into for stills (matches `read_header`).
                let needs_level5_replay = self.max_still_codestream_level
                    == JxlCodestreamLevel::Level10
                    && self
                        .core
                        .as_ref()
                        .and_then(|c| c.basic_info())
                        .is_some_and(|info| info.animation.is_some());
                if needs_level5_replay {
                    self.replay_animated_still_at_level5(input.total_len, pulse, step_stop)?;
                }
                self.header_replay_buf = Vec::new();
                self.is_container = self
                    .core
                    .as_ref()
                    .is_some_and(JxlDecoderInner::is_container);

                // Check stops and header geometry admission.
                if let Some(stop) = &self.stop_arc
                    && let Err(reason) = stop.check()
                {
                    return self.fail(StepError::Cancelled(reason));
                }
                if let Some(stop) = step_stop
                    && let Err(reason) = stop.check()
                {
                    return self.fail(StepError::Cancelled(reason));
                }

                let admission = HeaderAdmission {
                    mode: CodestreamAdmission::Still(self.max_still_codestream_level),
                    limits: self.limits.as_ref(),
                    orientation: self.orientation,
                };
                {
                    let core = self.core.as_ref().expect("core initialized");
                    let info = core.basic_info().expect("header complete");
                    if let Err(err) = admission.check_geometry(info) {
                        return self.fail_jxl(err);
                    }
                }

                let meta = {
                    let core = self.core.as_mut().expect("core initialized");
                    match configure_inner_header(
                        core,
                        &self.preferred,
                        self.native_limits.as_ref(),
                        self.cms.has_cms(),
                    ) {
                        Ok(m) => m,
                        Err(err) => return self.fail_jxl(err),
                    }
                };

                // Harvest any container metadata that preceded the codestream
                // (`Exif`, `xml `, `jhgm`, `hCdR`) directly from the native parser.
                self.harvest_core_metadata();

                // Defer final pixel emission/clamping until trailer resolution
                // whenever trailing boxes can alter output samples:
                // 1. `ReconstructHdr` needs trailing `jhgm`.
                // 2. An F32 SDR BT.709 container without pre-codestream `hCdR`
                //    or HDR `intensity_target` may carry a trailing `hCdR` box
                //    that disables SDR `[0.0, 1.0]` clamping (exact whole-file parity).
                let header_hdr = self.current_hdr(&meta);
                self.defer_pixels_for_trailer = self.reconstruct_in_stored_order
                    || (self.is_container && meta.should_clamp_f32(&header_hdr));
                // `streams_before_eof` reports confirmed *final* rows before EOF,
                // not provisional previews. Deferred trailers and bare single-frame
                // codestreams cannot emit final rows before EOF -> `Some(false)`;
                // non-deferred containers/animations depend on trailing boxes or
                // later frames unknown at `HeaderReady` -> `None`. Stored once so
                // the admitted answer stays stable across `Done` after `meta.take()`.
                self.streams_before_eof = if self.defer_pixels_for_trailer
                    || (!self.is_container && !meta.has_animation)
                {
                    Some(false)
                } else {
                    None
                };

                let (out_w, out_h) = if self.reconstruct_in_stored_order {
                    let applied =
                        still_output_orientation(self.orientation, meta.intrinsic_orientation);
                    applied.output_dimensions(meta.width, meta.height)
                } else {
                    self.extra_orientation
                        .output_dimensions(meta.width, meta.height)
                };
                self.output_width = out_w;
                self.output_height = out_h;
                self.output_spec = Some(meta.spec.clone());
                self.orientation_applied =
                    still_output_orientation(self.orientation, meta.intrinsic_orientation);
                self.image_info = Some(self.current_image_info(&meta));
                self.meta = Some(meta);
                self.state = State::EmitColorReady;
                if !self.reported_header {
                    self.reported_header = true;
                    if let Some(p) = Self::report_pulse(self.pulse.as_ref(), pulse) {
                        p.advance(1);
                    }
                }

                Ok(Progress::new(
                    consumed,
                    Event::Metadata(MetadataUpdate::HeaderReady),
                ))
            }
            Ok(ProcessingResult::NeedsMoreInput { size_hint, .. }) => {
                if input.reaches_end() {
                    return self.fail_jxl(whereat::at!(JxlError::UnexpectedEof(
                        "JXL: insufficient data for header".into()
                    )));
                }
                Ok(self.set_need_more(&input, consumed, size_hint))
            }
            Err(err) => self.fail_native(err),
        }
    }

    fn handle_frame_header(
        &mut self,
        input: Input<'_>,
        sink: &mut dyn DecodeRowSink,
        pulse: Option<&dyn zencodec::Pulse>,
        step_stop: Option<&dyn Stop>,
    ) -> Result<Progress, StepError<At<zencodec::CodecError>>> {
        if self.replay_tail_pos >= self.replay_tail.len() && input.offset != self.cursor {
            self.need = [InputRequest::at_least(self.cursor, 1)];
            self.has_need = true;
            return Ok(Progress::need(0));
        }
        let slice_for_step = if input.offset == self.cursor {
            input.bytes
        } else {
            &[]
        };
        let eof = input.offset == self.cursor && input.reaches_end();
        if self.replay_tail_pos >= self.replay_tail.len() && slice_for_step.is_empty() && !eof {
            return Ok(self.set_need_more(&input, 0, 1));
        }

        let (res, prefix_used, slice_used) = {
            let prefix = &self.replay_tail[self.replay_tail_pos..];
            let mut stream = StreamSliceInput::new(prefix, slice_for_step, eof);
            let core = self.core.as_mut().expect("core initialized");
            let r = Self::process_core(core, &mut stream, None, self.pulse.as_ref(), pulse);
            (r, stream.prefix_consumed(), stream.slice_consumed())
        };
        self.consume_replay_prefix(prefix_used);
        if slice_used > 0 {
            self.cursor += slice_used as u64;
        }

        match res {
            Ok(ProcessingResult::Complete { .. }) => {
                if !self.declared_frame_total {
                    self.declared_frame_total = true;
                    if let (Some(p), Some((units, is_last))) = (
                        Self::report_pulse(self.pulse.as_ref(), pulse),
                        self.core
                            .as_ref()
                            .and_then(JxlDecoderInner::current_frame_work_units),
                    ) {
                        let total_units = units.saturating_add(2);
                        let total = if is_last {
                            zencodec::how_far::Total::Exact(total_units)
                        } else {
                            zencodec::how_far::Total::Estimated(total_units)
                        };
                        let _ = p.set_total(total);
                    }
                }
                self.state = State::Pixels;
                let rest = if input.offset == self.cursor - slice_used as u64 {
                    Input::new(self.cursor, &slice_for_step[slice_used..])
                        .with_total_len_opt(input.total_len)
                } else {
                    input
                };
                self.handle_pixels(rest, slice_used, sink, pulse, step_stop)
            }
            Ok(ProcessingResult::NeedsMoreInput { size_hint, .. }) => {
                if eof {
                    return self.fail_jxl(whereat::at!(JxlError::UnexpectedEof(
                        "JXL: insufficient data for frame".into()
                    )));
                }
                Ok(self.set_need_more(&input, slice_used, size_hint))
            }
            Err(err) => self.fail_native(err),
        }
    }

    fn handle_pixels(
        &mut self,
        input: Input<'_>,
        prior_consumed: usize,
        sink: &mut dyn DecodeRowSink,
        pulse: Option<&dyn zencodec::Pulse>,
        step_stop: Option<&dyn Stop>,
    ) -> Result<Progress, StepError<At<zencodec::CodecError>>> {
        let meta = self.meta.clone().expect("meta ready before Pixels");
        let has_replay = self.replay_tail_pos < self.replay_tail.len();
        if !has_replay && input.offset != self.cursor {
            if prior_consumed > 0 {
                return Ok(self.set_need_more(&input, prior_consumed, 1));
            }
            self.need = [InputRequest::at_least(self.cursor, 1)];
            self.has_need = true;
            return Ok(Progress::need(0));
        }

        let slice_for_step = if input.offset == self.cursor {
            input.bytes
        } else {
            &[]
        };
        let eof = input.offset == self.cursor && input.reaches_end();

        // Direct-write fast path: complete input to EOF, authoritative sample
        // policy (`!defer_pixels_for_trailer`), no extra orientation transform,
        // and a direct-write sink that can lend all rows in one strided buffer.
        // Never borrows a final sink loan on partial/chunked delivery.
        let can_try_direct = !self.began
            && !has_replay
            && eof
            && !self.defer_pixels_for_trailer
            && self.extra_orientation.is_identity()
            && sink.prefers_direct_write();

        if can_try_direct {
            if let Err(err) = sink.begin(meta.width, meta.height, meta.spec.clone()) {
                return self.fail(StepError::Sink(err));
            }
            self.began = true;
            self.accepts_provisional = false;
            if sink.max_buffer_rows().get() >= meta.height {
                let row_meta = self.build_row_metadata(&meta);
                let mut view = match sink.provide_buffer_with_metadata(
                    BatchMeta::final_rows(0),
                    StripDimensions::new(meta.width, meta.height),
                    &meta.spec,
                    &row_meta,
                ) {
                    Ok(v) => v,
                    Err(err) => return self.fail(StepError::Sink(err)),
                };
                if view.width() != meta.width
                    || view.height() != meta.height
                    || view.format() != &meta.spec
                {
                    return self.fail(StepError::Sink(
                        "sink returned a buffer with a different geometry or descriptor".into(),
                    ));
                }

                let (res, slice_used) = if let Some((slab, stride)) = view.as_strided_mut()
                    && direct_output_buffer_compatible(
                        slab,
                        stride,
                        meta.height as usize,
                        meta.bytes_per_row,
                        meta.chosen.channel_type,
                    ) {
                    let output = JxlOutputBuffer::new_with_stride(
                        slab,
                        meta.height as usize,
                        meta.bytes_per_row,
                        stride,
                    );
                    let mut stream = StreamSliceInput::new(&[], slice_for_step, true);
                    let core = self.core.as_mut().expect("core initialized");
                    let r = Self::process_core(
                        core,
                        &mut stream,
                        Some(&mut [output]),
                        self.pulse.as_ref(),
                        pulse,
                    );
                    let used = stream.slice_consumed();
                    if matches!(r, Ok(ProcessingResult::Complete { .. })) {
                        let hdr = self.current_hdr(&meta);
                        if meta.should_clamp_f32(&hdr) {
                            clamp_f32_strided(
                                slab,
                                meta.height as usize,
                                meta.bytes_per_row,
                                stride,
                            );
                        }
                    }
                    (r, used)
                } else {
                    let mut storage = match alloc_pixel_storage(
                        meta.chosen.channel_type,
                        self.alloc_pref,
                        meta.buf_size,
                    ) {
                        Ok(s) => s,
                        Err(err) => return self.fail_jxl(err),
                    };
                    let output = JxlOutputBuffer::new(
                        storage.as_bytes_mut(),
                        meta.height as usize,
                        meta.bytes_per_row,
                    );
                    let mut stream = StreamSliceInput::new(&[], slice_for_step, true);
                    let core = self.core.as_mut().expect("core initialized");
                    let r = Self::process_core(
                        core,
                        &mut stream,
                        Some(&mut [output]),
                        self.pulse.as_ref(),
                        pulse,
                    );
                    let used = stream.slice_consumed();
                    if matches!(r, Ok(ProcessingResult::Complete { .. })) {
                        let hdr = self.current_hdr(&meta);
                        if meta.should_clamp_f32(&hdr) {
                            clamp_f32_buf(storage.as_bytes_mut());
                        }
                        let src = storage.as_bytes();
                        for y in 0..meta.height {
                            let row_start = y as usize * meta.bytes_per_row;
                            view.row_mut(y)
                                .copy_from_slice(&src[row_start..row_start + meta.bytes_per_row]);
                        }
                    }
                    (r, used)
                };
                drop(view);

                if slice_used > 0 {
                    self.cursor += slice_used as u64;
                }
                let total_consumed = prior_consumed + slice_used;

                return match res {
                    Ok(ProcessingResult::Complete { .. }) => {
                        self.state = State::Trailer;
                        Ok(Progress::new(
                            total_consumed,
                            Event::Rows {
                                meta: BatchMeta::final_rows(0),
                                rows: meta.height,
                            },
                        ))
                    }
                    Ok(ProcessingResult::NeedsMoreInput { .. }) => self.fail_jxl(whereat::at!(
                        JxlError::UnexpectedEof("JXL: insufficient data for pixels".into())
                    )),
                    Err(err) => self.fail_native(err),
                };
            }
        }

        // Streaming / buffered path (chunked delivery, forwarding sinks,
        // strip-bounded sinks, extra orientation transforms, or trailer-deferred
        // HDR / F32-clamp resolution).
        if !self.began && !self.defer_pixels_for_trailer {
            if let Err(err) = sink.begin(self.output_width, self.output_height, meta.spec.clone()) {
                return self.fail(StepError::Sink(err));
            }
            self.began = true;
            self.accepts_provisional =
                sink.accepts_provisional() && self.extra_orientation.is_identity();
        }

        if self.pixel_storage.is_none() {
            match alloc_pixel_storage(meta.chosen.channel_type, self.alloc_pref, meta.buf_size) {
                Ok(storage) => self.pixel_storage = Some(storage),
                Err(err) => return self.fail_jxl(err),
            }
        }

        let (res, prefix_used, slice_used) = {
            let prefix = &self.replay_tail[self.replay_tail_pos..];
            let storage = self.pixel_storage.as_mut().expect("storage allocated");
            let output = JxlOutputBuffer::new(
                storage.as_bytes_mut(),
                meta.height as usize,
                meta.bytes_per_row,
            );
            let mut stream = StreamSliceInput::new(prefix, slice_for_step, eof);
            let core = self.core.as_mut().expect("core initialized");
            // When intermediate previews are not requested, batch single-pass
            // multi-group HF sections for parallel decode/render instead of
            // locking the frame to the sequential incremental renderer.
            core.set_streaming_mode(if self.accepts_provisional {
                StreamingMode::Incremental
            } else {
                StreamingMode::ParallelBatches
            });
            let r = Self::process_core(
                core,
                &mut stream,
                Some(&mut [output]),
                self.pulse.as_ref(),
                pulse,
            );
            (r, stream.prefix_consumed(), stream.slice_consumed())
        };
        self.consume_replay_prefix(prefix_used);
        if slice_used > 0 {
            self.cursor += slice_used as u64;
        }
        let total_consumed = prior_consumed + slice_used;

        match res {
            Ok(ProcessingResult::Complete { .. }) => {
                let mut storage = self.pixel_storage.take().expect("storage present");
                if self.defer_pixels_for_trailer {
                    // Hold raw unclamped storage until trailing `hCdR` / `jhgm`
                    // boxes are drained and sample policy is authoritative.
                    self.deferred_storage = Some(storage);
                    self.state = State::Trailer;
                    let rest = if input.offset == self.cursor - slice_used as u64 {
                        Input::new(self.cursor, &slice_for_step[slice_used..])
                            .with_total_len_opt(input.total_len)
                    } else {
                        input
                    };
                    return self.handle_trailer(rest, total_consumed, sink, pulse, step_stop);
                }

                let hdr = self.current_hdr(&meta);
                if meta.should_clamp_f32(&hdr) {
                    clamp_f32_buf(storage.as_bytes_mut());
                }
                let mut pixels = match adopt_pixels(
                    storage,
                    meta.width,
                    meta.height,
                    meta.bytes_per_row,
                    meta.spec.clone(),
                ) {
                    Ok(buf) => buf.with_origin(meta.origin.clone()).with_hdr(hdr),
                    Err(err) => return self.fail_jxl(err),
                };
                measure_integer_depth(&mut pixels);

                let info = self.image_info.clone().expect("info ready");
                let (pixels, _) =
                    match JxlDecodeJob::apply_orientation_to_pixels(pixels, info, self.orientation)
                    {
                        Ok(pair) => pair,
                        Err(err) => return self.fail_jxl(err),
                    };
                let rows = pixels.height();
                if let Err(err) = sink.push_rows(BatchMeta::final_rows(0), pixels.as_view()) {
                    return self.fail(StepError::Sink(err));
                }
                drop(pixels);

                self.state = State::Trailer;
                Ok(Progress::new(
                    total_consumed,
                    Event::Rows {
                        meta: BatchMeta::final_rows(0),
                        rows,
                    },
                ))
            }
            Ok(ProcessingResult::NeedsMoreInput { size_hint, .. }) => {
                if eof {
                    return self.fail_jxl(whereat::at!(JxlError::UnexpectedEof(
                        "JXL: insufficient data for pixels".into()
                    )));
                }
                if self.accepts_provisional {
                    let data_advanced = prefix_used > 0 || slice_used > 0;
                    let completed = self
                        .core
                        .as_ref()
                        .and_then(|c| c.num_completed_passes())
                        .unwrap_or(0);
                    let try_initial_lf = !self.flushed_initial_lf && data_advanced;
                    let try_next_pass = completed > self.flushed_passes;
                    if try_initial_lf || try_next_pass {
                        let flushed = {
                            let storage = self.pixel_storage.as_mut().expect("storage allocated");
                            let output = JxlOutputBuffer::new(
                                storage.as_bytes_mut(),
                                meta.height as usize,
                                meta.bytes_per_row,
                            );
                            let core = self.core.as_mut().expect("core initialized");
                            Self::flush_core(core, &mut [output], self.pulse.as_ref(), pulse)
                        };
                        match flushed {
                            Ok(true) => {
                                self.flushed_initial_lf = true;
                                self.flushed_passes = completed;
                                let pass = self.emitted_provisional_passes;
                                self.emitted_provisional_passes =
                                    self.emitted_provisional_passes.saturating_add(1);
                                let hdr = self.current_hdr(&meta);
                                let storage =
                                    self.pixel_storage.as_mut().expect("storage allocated");
                                if meta.should_clamp_f32(&hdr) {
                                    clamp_f32_buf(storage.as_bytes_mut());
                                }
                                let view = match PixelView::new(
                                    storage.as_bytes(),
                                    meta.width,
                                    meta.height,
                                    meta.bytes_per_row,
                                    &meta.spec,
                                ) {
                                    Ok(v) => v.with_origin(&meta.origin).with_hdr(hdr),
                                    Err(err) => {
                                        return self.fail_jxl(whereat::at!(
                                            JxlError::InvalidInput(err.to_string())
                                        ));
                                    }
                                };
                                let batch = BatchMeta::new(0, false).with_pass(pass);
                                if let Err(err) = sink.push_rows(batch, view) {
                                    return self.fail(StepError::Sink(err));
                                }
                                return Ok(Progress::new(
                                    total_consumed,
                                    Event::Rows {
                                        meta: batch,
                                        rows: meta.height,
                                    },
                                ));
                            }
                            Ok(false) => {
                                if try_next_pass {
                                    self.flushed_passes = completed;
                                }
                            }
                            Err(err) => return self.fail_native(err),
                        }
                    }
                }
                Ok(self.set_need_more(&input, total_consumed, size_hint))
            }
            Err(err) => self.fail_native(err),
        }
    }

    fn handle_trailer(
        &mut self,
        input: Input<'_>,
        prior_consumed: usize,
        sink: &mut dyn DecodeRowSink,
        pulse: Option<&dyn zencodec::Pulse>,
        step_stop: Option<&dyn Stop>,
    ) -> Result<Progress, StepError<At<zencodec::CodecError>>> {
        let should_drain = self.is_container
            && self
                .core
                .as_ref()
                .is_some_and(|core| !core.has_more_frames());

        let mut total_consumed = prior_consumed;
        if should_drain {
            let has_replay = self.replay_tail_pos < self.replay_tail.len();
            if !has_replay && input.offset != self.cursor {
                if total_consumed > 0 {
                    return Ok(self.set_need_more(&input, total_consumed, 1));
                }
                self.need = [InputRequest::at_least(self.cursor, 1)];
                self.has_need = true;
                return Ok(Progress::need(0));
            }
            let slice_for_step = if input.offset == self.cursor {
                input.bytes
            } else {
                &[]
            };
            let eof = input.offset == self.cursor && input.reaches_end();

            let (res, prefix_used, slice_used) = {
                let prefix = &self.replay_tail[self.replay_tail_pos..];
                let mut stream = StreamSliceInput::new(prefix, slice_for_step, eof);
                let core = self.core.as_mut().expect("core initialized");
                let r = Self::process_core(core, &mut stream, None, self.pulse.as_ref(), pulse);
                (r, stream.prefix_consumed(), stream.slice_consumed())
            };
            self.consume_replay_prefix(prefix_used);
            if slice_used > 0 {
                self.cursor += slice_used as u64;
            }
            total_consumed += slice_used;

            match res {
                // Preserve native `Complete` unconditionally: the explicit-EOF
                // box parser returns `Complete` only when draining genuinely
                // finished (including size-0 `jxlc` where no trailing boxes can
                // follow on an open stream).
                Ok(ProcessingResult::Complete { .. }) => {
                    self.trailer_complete = true;
                }
                Ok(ProcessingResult::NeedsMoreInput { size_hint, .. }) => {
                    if !eof {
                        return Ok(self.set_need_more(&input, total_consumed, size_hint));
                    }
                    self.trailer_complete = true;
                }
                Err(err)
                    if err.error().stop_reason().is_some()
                        || err.error().kind() == jxl::api::ErrorClass::LimitExceeded =>
                {
                    return self.fail_native(err);
                }
                Err(_) => {
                    // Malformed trailing box after a decoded image ends the
                    // walk without failing the image (matches one-shot decode).
                    self.trailer_complete = true;
                }
            }
        } else {
            self.trailer_complete = !self.is_container;
        }

        self.harvest_core_metadata();
        let meta = self.meta.clone().expect("meta ready");

        // Deferred emission path (`ReconstructHdr` or F32 SDR container whose
        // clamping depends on final trailing `hCdR`).
        if let Some(mut storage) = self.deferred_storage.take() {
            let prev_info = self.image_info.clone();
            let hdr = self.current_hdr(&meta);
            if meta.should_clamp_f32(&hdr) {
                clamp_f32_buf(storage.as_bytes_mut());
            }
            let mut base_pixels = match adopt_pixels(
                storage,
                meta.width,
                meta.height,
                meta.bytes_per_row,
                meta.spec.clone(),
            ) {
                Ok(buf) => buf.with_origin(meta.origin.clone()).with_hdr(hdr.clone()),
                Err(err) => return self.fail_jxl(err),
            };
            measure_integer_depth(&mut base_pixels);

            let jxl_info = meta.to_jxl_info(hdr, self.exif.clone(), self.xmp.clone());
            let mut info = JxlDecodeJob::apply_policy(
                JxlDecodeJob::jxl_info_to_image_info(&jxl_info),
                &self.policy,
            );
            info = apply_gain_map_presence(
                info,
                self.gain_map.as_ref(),
                self.trailer_complete || !self.is_container,
            );

            #[cfg(feature = "reconstruct-hdr")]
            let (pixels, info) = if self.reconstruct_in_stored_order {
                match (self.gain_map_render, self.gain_map.as_ref()) {
                    (GainMapRender::ReconstructHdr { target_headroom }, Some(gm)) => {
                        let combined;
                        let stop_ref: &dyn Stop = match (self.stop_arc.as_deref(), step_stop) {
                            (Some(a), Some(b)) => {
                                combined = PairStop(a, b);
                                &combined
                            }
                            (Some(a), None) => a,
                            (None, Some(b)) => b,
                            (None, None) => &enough::Unstoppable,
                        };
                        match reconstruct_hdr_base(
                            base_pixels,
                            info,
                            gm,
                            target_headroom,
                            &self.preferred,
                            self.native_limits.as_ref(),
                            self.parallel,
                            stop_ref,
                            self.alloc_pref,
                            &self.cms,
                        ) {
                            Ok(pair) => pair,
                            Err(err) => return self.fail_jxl(err),
                        }
                    }
                    _ => (base_pixels, info),
                }
            } else {
                (base_pixels, info)
            };
            #[cfg(not(feature = "reconstruct-hdr"))]
            let (pixels, info) = (base_pixels, info);

            let hint = if self.reconstruct_in_stored_order && self.adjust_orientation {
                OrientationHint::ExactTransform(still_output_orientation(
                    self.orientation,
                    meta.intrinsic_orientation,
                ))
            } else {
                self.orientation
            };
            let (pixels, info) = match JxlDecodeJob::apply_orientation_to_pixels(pixels, info, hint)
            {
                Ok(pair) => pair,
                Err(err) => return self.fail_jxl(err),
            };

            let spec = pixels.format().clone();
            let w = pixels.width();
            let h = pixels.height();
            let metadata_changed = prev_info
                .as_ref()
                .is_some_and(|prev| metadata_differs(prev, &info));
            self.output_width = w;
            self.output_height = h;
            self.output_spec = Some(spec.clone());
            self.image_info = Some(info);

            if let Err(err) = sink.begin(w, h, spec) {
                return self.fail(StepError::Sink(err));
            }
            self.began = true;
            if let Err(err) = sink.push_rows(BatchMeta::final_rows(0), pixels.as_view()) {
                return self.fail(StepError::Sink(err));
            }
            drop(pixels);

            self.state = if metadata_changed {
                State::EmitUpdated
            } else {
                State::Finish
            };
            return Ok(Progress::new(
                total_consumed,
                Event::Rows {
                    meta: BatchMeta::final_rows(0),
                    rows: h,
                },
            ));
        }

        let updated_info = self.current_image_info(&meta);
        let metadata_changed = self
            .image_info
            .as_ref()
            .is_some_and(|prev| metadata_differs(prev, &updated_info));
        self.image_info = Some(updated_info);
        self.state = State::Finish;

        if metadata_changed {
            return Ok(Progress::new(
                total_consumed,
                Event::Metadata(MetadataUpdate::Updated),
            ));
        }

        self.handle_finish(total_consumed, sink, pulse, step_stop)
    }

    fn handle_finish(
        &mut self,
        consumed: usize,
        sink: &mut dyn DecodeRowSink,
        pulse: Option<&dyn zencodec::Pulse>,
        step_stop: Option<&dyn Stop>,
    ) -> Result<Progress, StepError<At<zencodec::CodecError>>> {
        self.check_stops(pulse)?;

        let meta = self.meta.take().expect("meta ready before Finish");
        let hdr = self.current_hdr(&meta);
        let jxl_info = meta.into_jxl_info(hdr, self.exif.take(), self.xmp.take());
        let final_info = self.image_info.clone().expect("info ready before Finish");
        let mut details = DecodeDetails::new(final_info);
        details.source_encoding = Some(Box::new(jxl_info));

        if let Some(gm) = self.gain_map.take() {
            let surface_components = match self.gain_map_render {
                GainMapRender::BaseOnly => false,
                GainMapRender::Components => true,
                #[cfg(feature = "reconstruct-hdr")]
                GainMapRender::ReconstructHdr { .. } => false,
                #[cfg(not(feature = "reconstruct-hdr"))]
                GainMapRender::ReconstructHdr { .. } => true,
                _ => {
                    return self.fail_jxl(whereat::at!(JxlError::InvalidInput(
                        "unrecognized GainMapRender mode".into()
                    )));
                }
            };
            if (self.extract_gain_map || surface_components)
                && let Err(err) = attach_gain_map_extras(
                    &mut details,
                    gm,
                    surface_components,
                    self.native_limits.as_ref(),
                    self.parallel,
                    self.stop_arc.clone(),
                    step_stop,
                    self.alloc_pref,
                    &self.cms,
                )
            {
                return self.fail_jxl(err);
            }
        }

        self.check_stops(pulse)?;
        if let Err(err) = sink.finish() {
            return self.fail(StepError::Sink(err));
        }

        let spec = self.output_spec.clone().expect("output spec ready");
        let has_alpha = spec.layout().order().has_alpha_slot();
        let output_info = OutputInfo::full_decode(self.output_width, self.output_height, spec)
            .with_alpha(has_alpha)
            .with_orientation_applied(self.orientation_applied);

        self.core = None;
        self.pixel_storage = None;
        self.deferred_storage = None;
        self.header_replay_buf = Vec::new();
        self.replay_tail = Vec::new();
        self.details = Some(details);
        self.state = State::Done(output_info.clone());
        if !self.reported_done {
            self.reported_done = true;
            if let Some(p) = Self::report_pulse(self.pulse.as_ref(), pulse) {
                p.advance(1);
            }
        }

        Ok(Progress::new(consumed, Event::Done(output_info)))
    }
}

/// Returns true when trailing container metadata added or refined EXIF, XMP,
/// HDR mastering/CLL, or gain-map availability beyond the header snapshot.
fn metadata_differs(prev: &ImageInfo, next: &ImageInfo) -> bool {
    prev.embedded_metadata.exif != next.embedded_metadata.exif
        || prev.embedded_metadata.xmp != next.embedded_metadata.xmp
        || prev.source_color.content_light_level != next.source_color.content_light_level
        || prev.source_color.mastering_display != next.source_color.mastering_display
        || (prev.gain_map != next.gain_map && next.gain_map.is_present())
}

#[cfg(feature = "reconstruct-hdr")]
struct PairStop<'a>(&'a dyn Stop, &'a dyn Stop);

#[cfg(feature = "reconstruct-hdr")]
impl Stop for PairStop<'_> {
    fn check(&self) -> Result<(), enough::StopReason> {
        self.0.check()?;
        self.1.check()
    }

    fn may_stop(&self) -> bool {
        self.0.may_stop() || self.1.may_stop()
    }
}

impl IncrementalDecode for JxlIncrementalDecoder {
    type Error = At<zencodec::CodecError>;

    fn step(
        &mut self,
        input: Input<'_>,
        sink: &mut dyn DecodeRowSink,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Progress, StepError<Self::Error>> {
        self.has_need = false;
        match &self.state {
            State::Done(info) => return Ok(Progress::new(0, Event::Done(info.clone()))),
            State::Failed => return Err(StepError::Finished),
            _ => {}
        }

        self.check_stops(pulse)?;
        self.check_input_limits(&input)?;
        let step_stop: Option<&dyn Stop> = pulse.map(|p| p as &dyn Stop);

        match self.state {
            State::Header => self.handle_header(input, pulse, step_stop),
            State::EmitColorReady => {
                self.state = State::FrameHeader;
                Ok(Progress::new(
                    0,
                    Event::Metadata(MetadataUpdate::ColorReady),
                ))
            }
            State::FrameHeader => self.handle_frame_header(input, sink, pulse, step_stop),
            State::Pixels => self.handle_pixels(input, 0, sink, pulse, step_stop),
            State::Trailer => self.handle_trailer(input, 0, sink, pulse, step_stop),
            State::EmitUpdated => {
                self.state = State::Finish;
                Ok(Progress::new(0, Event::Metadata(MetadataUpdate::Updated)))
            }
            State::Finish => self.handle_finish(0, sink, pulse, step_stop),
            State::Done(_) | State::Failed => unreachable!(),
        }
    }

    fn requested(&self) -> &[InputRequest] {
        if self.has_need { &self.need } else { &[] }
    }

    fn info(&self) -> Option<&ImageInfo> {
        self.image_info.as_ref()
    }

    fn take_details(&mut self) -> Option<DecodeDetails> {
        if matches!(self.state, State::Done(_)) {
            self.details.take()
        } else {
            None
        }
    }

    fn output_pixel_format(&self) -> Option<PixelFormat> {
        self.output_spec.clone()
    }

    fn streams_before_eof(&self) -> Option<bool> {
        self.streams_before_eof
    }
}
