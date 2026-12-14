use super::*;

/// Animation JPEG XL decoder (fully composited, O(1)-canvas streaming frames).
///
/// On the first call to `render_next_frame*()`, performs a zero-pixel
/// header-only admission scan (`scan_frames_only`) to validate frame
/// headers, cumulative frame/pixel/duration limits, and trailing container
/// metadata without allocating per-frame pixel buffers. Subsequent calls
/// decode one composited frame at a time into a single output buffer,
/// keeping memory bounded to O(1) canvases instead of buffering all frames.
///
/// An attempted native scan or decode that fails leaves this handle failed.
/// Preflight stop checks refuse without mutating state so retries with a
/// live pulse succeed. Native scanning and decoding poll both the borrowed
/// per-call render pulse (without requiring `Pulse::share`) and the
/// retained job pulse.
pub struct JxlAnimationFrameDecoder {
    data: Vec<u8>,
    limits: Option<ResourceLimits>,
    policy: DecodePolicy,
    pulse: Option<zencodec::SharedPulse>,
    preferred: Vec<PixelFormat>,
    mode: CodestreamAdmission,
    orientation: OrientationHint,
    cms: CmsProvider,
    /// Persistent streaming decoder state (lazily initialized on first render).
    state: Option<AnimationStreamState>,
    failure: Option<AnimationFailure>,
    /// Image info, populated at open and updated with trailing metadata/frame count.
    image_info: Option<Arc<ImageInfo>>,
    /// Loop count from the image header (`None` for stills), available immediately at open.
    loop_count: Option<u32>,
    /// Current frame for borrowed access via `render_next_frame` (dropped before next decode).
    current: Option<OwnedAnimationFrame>,
    /// Number of displayed frames to skip from the front.
    start_frame_index: u32,
}

struct AnimationStreamState {
    decoder: Option<NativeJxlDecoder<jxl_states::WithImageInfo>>,
    offset: usize,
    meta: DecodedHeaderMeta,
    hdr: zenpixels::HdrMetadata,
    clamp: bool,
    base_image_info: ImageInfo,
    alloc_pref: zencodec::resources::AllocPreference,
    durations: Vec<zencodec::animation::FrameDuration>,
    total_frames: u32,
    loop_count: Option<u32>,
    next_frame_index: u32,
    ended: bool,
    declared_total: bool,
}

#[derive(Clone, Debug)]
struct AnimationFailure(Arc<At<JxlError>>);

impl AnimationFailure {
    fn to_codec_error(&self) -> At<zencodec::CodecError> {
        whereat::at!(zencodec::CodecError::from_parts(
            Some("zenjxl"),
            self.0.error().category(),
            Box::new(self.clone()),
        ))
    }
}

impl core::fmt::Display for AnimationFailure {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.0.fmt(f)
    }
}

// Keep the original located error as a typed cause on every failed render.
impl core::error::Error for AnimationFailure {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

impl JxlAnimationFrameDecoder {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        data: Vec<u8>,
        limits: Option<ResourceLimits>,
        policy: DecodePolicy,
        pulse: Option<zencodec::SharedPulse>,
        preferred: Vec<PixelFormat>,
        mode: CodestreamAdmission,
        orientation: OrientationHint,
        cms: CmsProvider,
        image_info: Arc<ImageInfo>,
        loop_count: Option<u32>,
        start_frame_index: u32,
    ) -> Self {
        Self {
            data,
            limits,
            policy,
            pulse,
            preferred,
            mode,
            orientation,
            cms,
            state: None,
            failure: None,
            image_info: Some(image_info),
            loop_count,
            current: None,
            start_frame_index,
        }
    }

    fn check_stop(&self, pulse: Option<&dyn zencodec::Pulse>) -> Result<(), At<JxlError>> {
        for control in [
            self.pulse.as_ref().map(|job| job as &dyn zencodec::Pulse),
            pulse,
        ]
        .into_iter()
        .flatten()
        {
            control
                .check()
                .map_err(|reason| whereat::at!(JxlError::Cancelled(reason)))?;
        }
        Ok(())
    }

    /// Lazily run zero-pixel header-only admission (`scan_frames_only`) and
    /// initialize the persistent O(1)-canvas streaming decoder.
    fn initialize_streaming(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), At<JxlError>> {
        let alloc_pref = self
            .limits
            .as_ref()
            .map(|l| l.prefer_fallible_allocations)
            .unwrap_or_default();
        let native_limits = JxlDecodeJob::to_native_limits(&self.limits);
        // Combine retained job pulse and borrowed per-call pulse cleanly
        // without duplicating the retained stop into `options.stop`.
        let combined_pulse;
        let active_pulse: Option<&dyn zencodec::Pulse> = match (self.pulse.as_ref(), pulse) {
            (Some(retained), Some(step)) => {
                combined_pulse = zencodec::how_far::WithStop::borrowed(step, retained);
                Some(&combined_pulse)
            }
            (Some(retained), None) => Some(retained),
            (None, Some(step)) => Some(step),
            (None, None) => None,
        };
        let active_stop: Option<&dyn Stop> = active_pulse.map(|p| p as &dyn Stop);
        let adjust_orientation = JxlDecodeJob::decoder_adjust_orientation(self.orientation);
        let cms = self.cms.clone();

        let make_options = || {
            let mut options = JxlDecoderOptions::default()
                .with_adjust_orientation(adjust_orientation)
                .with_reject_progressive(!self.policy.resolve_progressive(true));
            cms.apply(&mut options);
            if let Some(parallel) = policy_to_parallel(&self.limits) {
                options = options.with_parallel(parallel);
            }
            options
        };
        let admission = HeaderAdmission {
            mode: self.mode,
            limits: self.limits.as_ref(),
            orientation: self.orientation,
        };

        // Pass 1: header-only scan (`scan_frames_only`) allocates zero
        // per-frame pixel buffers while enforcing `max_frame_headers`,
        // `max_frames`, `max_total_pixels`, `max_animation_ms`, and
        // truncation checks before delivering frame 0.
        let mut scan_input: &[u8] = &self.data;
        let mut scan_decoder = read_header_with_stop(
            &mut scan_input,
            || make_options().with_scan_frames_only(true),
            Some(admission),
            active_stop,
        )?;

        let basic_info = scan_decoder.basic_info();
        let animation_clock = basic_info
            .animation
            .as_ref()
            .map(|a| (a.tps_numerator, a.tps_denominator));
        if animation_clock.is_some_and(|(n, d)| n == 0 || d == 0) {
            return Err(whereat::at!(JxlError::MalformedImage(
                "invalid animation clock".into()
            )));
        }
        let loop_count = basic_info.animation.as_ref().map(|a| a.num_loops);

        let meta = configure_decoder_header(
            &mut scan_decoder,
            &self.preferred,
            native_limits.as_ref(),
            cms.has_cms(),
            true,
        )?;
        // Gate O(1) single-canvas output memory upfront before allocating
        // any pixel buffer.
        if let Some(ref limits) = self.limits {
            limits
                .check_memory(meta.buf_size as u64)
                .map_err(|e| whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind())))?;
        }

        let hdr = hdr_metadata(&self.data, meta.intensity_target);
        let clamp = meta.should_clamp_f32(&hdr);
        let base_jxl_info = meta.to_jxl_info(hdr.clone(), None, None);
        let base_image_info = JxlDecodeJob::apply_policy(
            JxlDecodeJob::jxl_info_to_image_info(&base_jxl_info),
            &self.policy,
        );

        let mut durations = Vec::new();
        let mut total_frames = 0u32;
        let mut total_ticks: u128 = 0;

        loop {
            self.check_stop(pulse)?;
            let next_count = total_frames.checked_add(1).ok_or_else(|| {
                whereat::at!(JxlError::InvalidInput(
                    "animation frame count overflow".into(),
                ))
            })?;
            if let Some(ref limits) = self.limits {
                limits
                    .check_frames(next_count)
                    .map_err(|e| whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind())))?;
                let total_pixels = u64::from(meta.width)
                    .saturating_mul(u64::from(meta.height))
                    .saturating_mul(u64::from(next_count));
                limits
                    .check_total_pixels(total_pixels)
                    .map_err(|e| whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind())))?;
            }

            let result = match active_pulse {
                Some(p) => scan_decoder.process_with_pulse(&mut scan_input, p),
                None => scan_decoder.process(&mut scan_input),
            }
            .map_err(|e| e.map_error(map_err))?;
            let scan_fi = match result {
                ProcessingResult::Complete { result } => result,
                ProcessingResult::NeedsMoreInput { .. } => {
                    return Err(whereat::at!(JxlError::UnexpectedEof(
                        "JXL: insufficient data for animation frame header".into(),
                    )));
                }
            };
            self.check_stop(pulse)?;

            let duration = if let Some((numerator, denominator)) = animation_clock {
                let frame = scan_fi
                    .scanned_frames()
                    .get(total_frames as usize)
                    .ok_or_else(|| {
                        whereat::at!(JxlError::InvalidState(
                            "missing animation frame timing".into()
                        ))
                    })?;
                total_ticks = total_ticks.saturating_add(u128::from(frame.duration_ticks));
                if let Some(ref limits) = self.limits {
                    let ms = (total_ticks
                        .saturating_mul(u128::from(denominator))
                        .saturating_mul(1000))
                    .div_ceil(u128::from(numerator));
                    limits
                        .check_animation_ms(u64::try_from(ms).unwrap_or(u64::MAX))
                        .map_err(|e| {
                            whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind()))
                        })?;
                }
                zencodec::animation::FrameDuration::new(
                    u64::from(frame.duration_ticks) * u64::from(denominator),
                    numerator,
                )
                .map_err(|_| {
                    whereat::at!(JxlError::MalformedImage("invalid animation clock".into()))
                })?
            } else {
                zencodec::animation::FrameDuration::from_millis(0)
            };
            durations.push(duration);

            let skip_result = match active_pulse {
                Some(p) => scan_fi.skip_frame_with_pulse(&mut scan_input, p),
                None => scan_fi.skip_frame(&mut scan_input),
            }
            .map_err(|e| e.map_error(map_err))?;
            let next_scan = match skip_result {
                ProcessingResult::Complete { result } => result,
                ProcessingResult::NeedsMoreInput { .. } => {
                    return Err(whereat::at!(JxlError::UnexpectedEof(
                        "JXL: insufficient data for frame pixels".into(),
                    )));
                }
            };

            total_frames = next_count;
            if !next_scan.has_more_frames() {
                scan_decoder = next_scan;
                break;
            }
            scan_decoder = next_scan;
        }

        let mut exif = scan_decoder.take_exif();
        let mut xmp = scan_decoder.take_xmp();
        macro_rules! merge_trailing {
            ($d:expr) => {{
                let mut d = $d;
                exif = d.take_exif().or(exif.take());
                xmp = d.take_xmp().or(xmp.take());
            }};
        }
        let trailing = match active_pulse {
            Some(p) => scan_decoder.process_with_pulse(&mut scan_input, p),
            None => scan_decoder.process(&mut scan_input),
        };
        match trailing {
            Ok(ProcessingResult::Complete { result }) => merge_trailing!(result),
            Ok(ProcessingResult::NeedsMoreInput { fallback, .. }) => {
                merge_trailing!(fallback)
            }
            Err(error)
                if error.error().stop_reason().is_some()
                    || error.error().kind() == jxl::api::ErrorClass::LimitExceeded =>
            {
                return Err(error.map_error(map_err));
            }
            Err(_) => {}
        }
        self.check_stop(pulse)?;

        // Pass 2 setup: open a persistent streaming decoder positioned
        // right after the image header, ready to decode one composited
        // frame per `render_next_frame*` call.
        let mut stream_input: &[u8] = &self.data;
        let mut stream_decoder = read_header_with_stop(
            &mut stream_input,
            make_options,
            Some(admission),
            active_stop,
        )?;
        let _ = configure_decoder_header(
            &mut stream_decoder,
            &self.preferred,
            native_limits.as_ref(),
            cms.has_cms(),
            true,
        )?;
        let offset = self.data.len() - stream_input.len();

        let jxl_info = meta.to_jxl_info(hdr.clone(), exif, xmp);
        let mut image_info = JxlDecodeJob::report_probe_for_hint(
            JxlDecodeJob::jxl_info_to_image_info(&jxl_info),
            self.orientation,
        );
        if jxl_info.has_animation {
            image_info = image_info.with_sequence(zencodec::ImageSequence::Animation {
                frame_count: Some(total_frames),
                loop_count,
                random_access: false,
            });
        }
        let image_info = Arc::new(JxlDecodeJob::apply_policy(image_info, &self.policy));

        self.image_info = Some(image_info);
        self.state = Some(AnimationStreamState {
            decoder: Some(stream_decoder),
            offset,
            meta,
            hdr,
            clamp,
            base_image_info,
            alloc_pref,
            durations,
            total_frames,
            loop_count,
            next_frame_index: 0,
            ended: false,
            declared_total: false,
        });

        Ok(())
    }

    fn decode_one_visible_frame(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Option<OwnedAnimationFrame>, At<JxlError>> {
        let combined_pulse;
        let active_pulse: Option<&dyn zencodec::Pulse> = match (self.pulse.as_ref(), pulse) {
            (Some(retained), Some(step)) => {
                combined_pulse = zencodec::how_far::WithStop::borrowed(step, retained);
                Some(&combined_pulse)
            }
            (Some(retained), None) => Some(retained),
            (None, Some(step)) => Some(step),
            (None, None) => None,
        };

        loop {
            if let Some(p) = active_pulse {
                p.check()
                    .map_err(|reason| whereat::at!(JxlError::Cancelled(reason)))?;
            }
            let state = self
                .state
                .as_mut()
                .expect("animation stream initialized before frame decode");
            if state.ended {
                return Ok(None);
            }
            let decoder = state.decoder.take().ok_or_else(|| {
                whereat::at!(JxlError::InvalidState(
                    "animation decoder not active".into(),
                ))
            })?;
            let mut input: &[u8] = &self.data[state.offset..];
            let result = match active_pulse {
                Some(p) => decoder.process_with_pulse(&mut input, p),
                None => decoder.process(&mut input),
            }
            .map_err(|e| e.map_error(map_err))?;
            let decoder_fi = match result {
                ProcessingResult::Complete { result } => result,
                ProcessingResult::NeedsMoreInput { .. } => {
                    return Err(whereat::at!(JxlError::UnexpectedEof(
                        "JXL: insufficient data for animation frame header".into(),
                    )));
                }
            };
            if !state.declared_total
                && let Some(p) = active_pulse
                && zencodec::how_far::Report::may_report(p)
            {
                state.declared_total = true;
                let (units, is_last) = decoder_fi.frame_work_units();
                let total = if state.total_frames == 1 && is_last {
                    zencodec::how_far::Total::Exact(units)
                } else {
                    zencodec::how_far::Total::Estimated(
                        units.saturating_mul(u64::from(state.total_frames)),
                    )
                };
                let _ = p.set_total(total);
            }
            if let Some(p) = active_pulse {
                p.check()
                    .map_err(|reason| whereat::at!(JxlError::Cancelled(reason)))?;
            }

            let frame_index = state.next_frame_index;
            let duration = state
                .durations
                .get(frame_index as usize)
                .copied()
                .ok_or_else(|| {
                    whereat::at!(JxlError::InvalidState(
                        "missing animation frame timing".into(),
                    ))
                })?;

            let mut buf = alloc_pixel_storage(
                state.meta.chosen.channel_type,
                state.alloc_pref,
                state.meta.buf_size,
            )?;
            let output = JxlOutputBuffer::new(
                buf.as_bytes_mut(),
                state.meta.height as usize,
                state.meta.bytes_per_row,
            );

            let result = match active_pulse {
                Some(p) => decoder_fi.process_with_pulse(&mut input, &mut [output], p),
                None => decoder_fi.process(&mut input, &mut [output]),
            }
            .map_err(|e| e.map_error(map_err))?;
            let next_decoder = match result {
                ProcessingResult::Complete { result } => result,
                ProcessingResult::NeedsMoreInput { .. } => {
                    return Err(whereat::at!(JxlError::UnexpectedEof(
                        "JXL: insufficient data for frame pixels".into(),
                    )));
                }
            };

            state.offset = self.data.len() - input.len();
            state.next_frame_index = frame_index.saturating_add(1);
            let has_more = next_decoder.has_more_frames();
            state.ended = !has_more;
            state.decoder = Some(next_decoder);

            // Frames before `start_frame_index` are still decoded so
            // reference/blend state stays exact, then immediately dropped
            // to keep peak memory O(1).
            if frame_index < self.start_frame_index {
                continue;
            }

            if state.clamp {
                clamp_f32_buf(buf.as_bytes_mut());
            }
            let pixel_buf = adopt_pixels(
                buf,
                state.meta.width,
                state.meta.height,
                state.meta.bytes_per_row,
                state.meta.spec.clone(),
            )?
            .with_origin(state.meta.origin.clone())
            .with_hdr(state.hdr.clone());
            let (pixel_buf, _) = JxlDecodeJob::apply_orientation_to_pixels(
                pixel_buf,
                state.base_image_info.clone(),
                self.orientation,
            )?;
            return Ok(Some(OwnedAnimationFrame::with_duration(
                pixel_buf,
                duration,
                frame_index,
            )));
        }
    }

    fn decode_next_frame(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Option<OwnedAnimationFrame>, At<zencodec::CodecError>> {
        if let Some(failure) = &self.failure {
            return Err(failure.to_codec_error());
        }
        // Preflight stop refuses without mutating handle state or consuming
        // the next frame, so retries with a live pulse succeed.
        self.check_stop(pulse).map_err(zencodec::CodecError::of)?;
        if self.state.is_none()
            && let Err(error) = self.initialize_streaming(pulse)
        {
            // Do not restart native header-work accounting on a render retry.
            let failure = AnimationFailure(Arc::new(error));
            let error = failure.to_codec_error();
            self.failure = Some(failure);
            return Err(error);
        }
        // Drop any previously borrowed frame before allocating the next
        // canvas so peak output storage stays strictly O(1).
        self.current = None;
        match self.decode_one_visible_frame(pulse) {
            Ok(frame) => Ok(frame),
            Err(error) => {
                if let Some(state) = self.state.as_mut() {
                    state.decoder = None;
                }
                let failure = AnimationFailure(Arc::new(error));
                let error = failure.to_codec_error();
                self.failure = Some(failure);
                Err(error)
            }
        }
    }
}

impl zencodec::decode::AnimationFrameDecoder for JxlAnimationFrameDecoder {
    type Error = At<zencodec::CodecError>;

    fn wrap_sink_error(err: SinkError) -> At<zencodec::CodecError> {
        JxlError::Sink(err).into()
    }

    fn info(&self) -> &ImageInfo {
        self.image_info
            .as_ref()
            .expect("info() called before initialization")
    }

    fn frame_count(&self) -> Option<u32> {
        self.state.as_ref().map(|s| s.total_frames)
    }

    fn loop_count(&self) -> Option<u32> {
        self.state
            .as_ref()
            .map_or(self.loop_count, |s| s.loop_count)
    }

    fn render_next_frame(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Option<AnimationFrame<'_>>, At<zencodec::CodecError>> {
        self.current = self.decode_next_frame(pulse)?;
        Ok(self.current.as_ref().map(|f| f.as_animation_frame()))
    }

    fn render_next_frame_to_sink(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
        sink: &mut dyn zencodec::decode::DecodeRowSink,
    ) -> Result<Option<OutputInfo>, At<zencodec::CodecError>> {
        // Drives O(1)-canvas `render_next_frame` + `wrap_sink_error` and
        // avoids invoking `sink.begin()` if frame decoding fails or stops.
        zencodec::helpers::copy_frame_to_sink(self, pulse, sink)
    }

    fn render_next_frame_owned(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Option<OwnedAnimationFrame>, At<zencodec::CodecError>> {
        self.decode_next_frame(pulse)
    }
}
