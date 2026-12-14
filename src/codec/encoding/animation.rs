use super::*;

// ── JxlAnimationFrameEncoder ──────────────────────────────────────────────

/// Animation JPEG XL encoder.
///
/// Buffers input frames with exact rational clock planning (`tps_numerator`
/// `1..=2^30`, `tps_denominator` `1..=1024`), cumulative admission checks
/// (`max_frames`, `max_total_pixels`, `max_animation_ms`, `max_memory`,
/// `max_output_bytes`), and per-row stop polling, then encodes through
/// `jxl-encoder`'s `EncodeRequest::encode_animation` with full color
/// signaling (CICP/ICC), HDR (`hCdR`/intensity target), EXIF/XMP metadata,
/// subtracted memory budget, and combined job/call cancellation.
pub struct JxlAnimationFrameEncoder {
    encoder: JxlEncoder,
    declaration: Option<(u32, u32, PixelFormat, Option<u32>)>,
    loop_count: Option<u32>,
    /// Duration per frame in ticks of `tps_numerator / tps_denominator`.
    frames: Vec<u32>,
    tps_numerator: u32,
    tps_denominator: u32,
    timing: zencodec::animation::TimingQuantizer,
    /// Raw pixel data for each frame (owned tightly packed copies).
    pixel_data: Vec<Vec<u8>>,
    /// Total accumulated pixel data in bytes (for memory limit checking).
    accumulated_bytes: u64,
    width: u32,
    height: u32,
    layout: Option<PixelLayout>,
    first_format: Option<PixelFormat>,
    first_origin: Option<zenpixels::ColorOrigin>,
    first_hdr: HdrMetadata,
}

impl JxlAnimationFrameEncoder {
    pub(super) fn from_encoder(encoder: JxlEncoder, loop_count: Option<u32>) -> Self {
        Self {
            encoder,
            declaration: None,
            loop_count,
            frames: Vec::new(),
            tps_numerator: 1,
            tps_denominator: 1,
            timing: zencodec::animation::TimingQuantizer::new(1000, u64::from(u32::MAX))
                .expect("valid millisecond clock"),
            pixel_data: Vec::new(),
            accumulated_bytes: 0,
            width: 0,
            height: 0,
            layout: None,
            first_format: None,
            first_origin: None,
            first_hdr: HdrMetadata::default(),
        }
    }

    /// Choose an exact native clock fitting the bitstream (`tps_numerator`
    /// in `1..=2^30`, `tps_denominator` in `1..=1024`, frame duration in
    /// `1..=u32::MAX`). Plans all rescaling atomically before accepting input.
    /// Zero denotes a native helper frame and is rejected for displayed frames.
    fn plan_clock(
        &self,
        duration: zencodec::animation::FrameDuration,
    ) -> Option<(u32, u32, u32, u32)> {
        fn gcd(mut a: u128, mut b: u128) -> u128 {
            while b != 0 {
                (a, b) = (b, a % b);
            }
            a
        }
        if duration.numerator() == 0 {
            return None;
        }
        let incoming_den = u128::from(duration.denominator());
        let (common_den, old_num, incoming_num, common_num) = if self.frames.is_empty() {
            let numerator = u128::from(duration.numerator());
            (incoming_den, numerator, numerator, numerator)
        } else {
            let old_den = u128::from(self.tps_numerator);
            let common_den = (old_den / gcd(old_den, incoming_den)).checked_mul(incoming_den)?;
            let old_num = u128::from(self.tps_denominator).checked_mul(common_den / old_den)?;
            let incoming_num =
                u128::from(duration.numerator()).checked_mul(common_den / incoming_den)?;
            (
                common_den,
                old_num,
                incoming_num,
                gcd(old_num, incoming_num),
            )
        };
        let reduce = gcd(common_num, common_den);
        let clock_num = common_den / reduce;
        if clock_num == 0 || clock_num > (1u128 << 30) {
            return None;
        }
        // Split a large tick period into a representable denominator
        // (`1..=1024`) and more ticks, admitting durations > `u32::MAX` s.
        let period_num = common_num / reduce;
        let clock_den = (1..=period_num.min(1024))
            .rev()
            .find(|d| period_num.is_multiple_of(*d))?;
        let tick_units = clock_den * reduce;
        let factor = u32::try_from(old_num / tick_units).ok()?;
        for &ticks in &self.frames {
            ticks.checked_mul(factor)?;
        }
        let incoming_ticks = u32::try_from(incoming_num / tick_units).ok()?;
        if incoming_ticks == 0 {
            return None;
        }
        Some((clock_num as u32, clock_den as u32, factor, incoming_ticks))
    }

    fn push_frame_planned(
        &mut self,
        pixels: PixelView<'_>,
        clock_plan: (u32, u32, u32, u32),
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), At<zencodec::CodecError>> {
        let (clock_num, clock_den, previous_factor, ticks) = clock_plan;
        (move || -> Result<(), At<JxlError>> {
            let combined_stop;
            let active_stop: Option<&dyn Stop> = match (self.encoder.pulse.as_ref(), pulse) {
                (Some(retained), Some(step)) => {
                    combined_stop = zencodec::how_far::WithStop::borrowed(step, retained);
                    Some(&combined_stop)
                }
                (Some(retained), None) => Some(retained),
                (None, Some(step)) => Some(step),
                (None, None) => None,
            };
            let check_stop = || -> Result<(), At<JxlError>> {
                if let Some(s) = active_stop {
                    s.check()
                        .map_err(|e| whereat::at!(JxlError::Cancelled(e)))?;
                }
                Ok(())
            };
            check_stop()?;

            if let Some((width, height, format, count)) = &self.declaration
                && (pixels.width() != *width
                    || pixels.height() != *height
                    || pixels.format() != format
                    || count.is_some_and(|n| self.frames.len() >= n as usize))
            {
                return Err(whereat::at!(JxlError::InvalidInput(
                    "frame differs from the animation declaration".into()
                )));
            }

            let desc = pixels.format();
            let w = pixels.width();
            let h = pixels.height();
            if w == 0
                || h == 0
                || desc
                    .color()
                    .range()
                    .is_some_and(|r| r != zenpixels::SignalRange::Full)
                || desc.color().alpha() == zenpixels::AlphaMode::Premultiplied
                || (matches!(self.encoder.mode, JxlEncMode::Lossless(_))
                    && desc.layout().sample() == SampleType::F32)
            {
                return Err(whereat::at!(JxlError::UnsupportedOperation(
                    UnsupportedOperation::PixelFormat
                )));
            }
            if matches!(desc.color(), ColorSpace::Untagged { .. })
                || desc.color().transfer() == Some(Transfer::Unknown)
            {
                return Err(whereat::at!(JxlError::InvalidInput(
                    "animation input needs an explicit color interpretation".into(),
                )));
            }

            let pf = desc.layout().order();
            let strip_padding = desc.layout().sample() == SampleType::U8
                && matches!(pf, ChannelOrder::Rgbx | ChannelOrder::Bgrx);
            let layout = if strip_padding {
                PixelLayout::Rgb8
            } else {
                JxlEncoder::descriptor_to_layout(desc)?
            };

            if self.pixel_data.is_empty() {
                if let Some(ref limits) = self.encoder.limits {
                    limits.check_dimensions(w, h).map_err(|e| {
                        whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind()))
                    })?;
                }
            } else if w != self.width || h != self.height {
                return Err(whereat::at!(JxlError::InvalidInput(
                    "animation frame dimensions must match first frame".into(),
                )));
            } else if self.layout != Some(layout) {
                return Err(whereat::at!(JxlError::InvalidInput(
                    "animation frame pixel layout must match first frame".into(),
                )));
            } else if self.first_format.as_ref() != Some(desc)
                || self.first_origin.as_ref() != pixels.origin()
                || self.first_hdr != pixels.hdr()
            {
                return Err(whereat::at!(JxlError::InvalidInput(
                    "animation frames must share precision and color interpretation".into(),
                )));
            }

            let count = u32::try_from(self.frames.len())
                .ok()
                .and_then(|n| n.checked_add(1))
                .ok_or_else(|| {
                    whereat::at!(JxlError::InvalidInput(
                        "animation frame count overflow".into()
                    ))
                })?;
            if let Some(ref limits) = self.encoder.limits {
                limits
                    .check_frames(count)
                    .map_err(|e| whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind())))?;
                limits
                    .check_total_pixels(
                        u64::from(w)
                            .saturating_mul(u64::from(h))
                            .saturating_mul(u64::from(count)),
                    )
                    .map_err(|e| whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind())))?;
                let total_ticks: u128 = self
                    .frames
                    .iter()
                    .map(|&v| u128::from(v) * u128::from(previous_factor))
                    .sum::<u128>()
                    + u128::from(ticks);
                let total_ms =
                    (total_ticks * u128::from(clock_den) * 1000).div_ceil(u128::from(clock_num));
                limits
                    .check_animation_ms(u64::try_from(total_ms).unwrap_or(u64::MAX))
                    .map_err(|e| whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind())))?;
            }

            let frame_bytes = u64::from(w)
                .checked_mul(u64::from(h))
                .and_then(|px| px.checked_mul(layout.bytes_per_pixel() as u64))
                .ok_or_else(|| {
                    whereat::at!(JxlError::InvalidInput("animation size overflow".into()))
                })?;
            let accumulated_bytes =
                self.accumulated_bytes
                    .checked_add(frame_bytes)
                    .ok_or_else(|| {
                        whereat::at!(JxlError::InvalidInput("animation size overflow".into()))
                    })?;
            // Check accumulated memory BEFORE allocating the frame buffer.
            if let Some(ref limits) = self.encoder.limits {
                limits
                    .check_memory(accumulated_bytes)
                    .map_err(|e| whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind())))?;
            }

            // Atomically validate first-frame color signaling and HDR envelope
            // before mutating encoder state or allocating frame storage.
            if self.pixel_data.is_empty() {
                let prev_color = self.encoder.pixels_color.replace(desc.color().clone());
                let prev_origin = self.encoder.pixels_origin.clone();
                let prev_hdr = self.encoder.pixels_hdr.clone();
                self.encoder.pixels_origin = pixels.origin().cloned();
                self.encoder.pixels_hdr = pixels.hdr();
                let color_check = self.encoder.resolve_jxl_color(layout).map(|_| ());
                let hdr = self.encoder.metadata.as_ref().map_or_else(
                    || self.encoder.pixels_hdr.clone(),
                    |meta| {
                        HdrMetadata::new(
                            meta.content_light_level
                                .or(self.encoder.pixels_hdr.content_light_level),
                            meta.mastering_display.or(self.encoder.pixels_hdr.mastering),
                        )
                    },
                );
                let hdr_ok = crate::hdr::encode(hdr).is_some();
                if color_check.is_err() || !hdr_ok {
                    self.encoder.pixels_color = prev_color;
                    self.encoder.pixels_origin = prev_origin;
                    self.encoder.pixels_hdr = prev_hdr;
                    color_check?;
                    return Err(whereat::at!(JxlError::InvalidInput(
                        "HDR mastering display is outside the hCdR grid".into(),
                    )));
                }
            }

            let frame_bytes_usize = usize::try_from(frame_bytes).map_err(|_| {
                whereat::at!(JxlError::InvalidInput("frame byte size overflow".into()))
            })?;
            let mut frame_data = Vec::new();
            frame_data
                .try_reserve_exact(frame_bytes_usize)
                .map_err(|_| {
                    whereat::at!(JxlError::OutOfMemory("animation allocation failed".into()))
                })?;
            for y in 0..h {
                check_stop()?;
                let row = pixels.row(y);
                if strip_padding {
                    if matches!(pf, ChannelOrder::Rgbx) {
                        for px in row.as_chunks::<4>().0 {
                            frame_data.extend_from_slice(&px[..3]);
                        }
                    } else {
                        for px in row.as_chunks::<4>().0 {
                            frame_data.extend_from_slice(&[px[2], px[1], px[0]]);
                        }
                    }
                } else {
                    frame_data.extend_from_slice(row);
                }
            }
            self.frames.try_reserve(1).map_err(|_| {
                whereat::at!(JxlError::OutOfMemory("animation allocation failed".into()))
            })?;
            self.pixel_data.try_reserve(1).map_err(|_| {
                whereat::at!(JxlError::OutOfMemory("animation allocation failed".into()))
            })?;

            self.accumulated_bytes = accumulated_bytes;
            self.width = w;
            self.height = h;
            if self.layout.is_none() {
                self.layout = Some(layout);
                self.first_format = Some(desc.clone());
                self.first_origin = pixels.origin().cloned();
                self.first_hdr = pixels.hdr();
            }
            for previous in &mut self.frames {
                *previous *= previous_factor;
            }
            self.pixel_data.push(frame_data);
            self.frames.push(ticks);
            self.tps_numerator = clock_num;
            self.tps_denominator = clock_den;
            Ok(())
        })()
        .map_err(zencodec::CodecError::of)
    }
}

impl zencodec::encode::AnimationFrameEncoder for JxlAnimationFrameEncoder {
    type Error = At<zencodec::CodecError>;

    fn reject(op: UnsupportedOperation) -> At<zencodec::CodecError> {
        JxlError::from(op).into()
    }

    fn begin(
        &mut self,
        width: u32,
        height: u32,
        format: PixelFormat,
        frame_count: Option<u32>,
    ) -> Result<zencodec::encode::AnimationOutputTiming, Self::Error> {
        (|| -> Result<_, At<JxlError>> {
            if let Some(pulse) = &self.encoder.pulse {
                pulse
                    .check()
                    .map_err(|e| whereat::at!(JxlError::Cancelled(e)))?;
            }
            if self.declaration.is_some() || !self.frames.is_empty() {
                return Err(whereat::at!(JxlError::InvalidState(
                    "animation already started".into()
                )));
            }
            if width == 0 || height == 0 || frame_count == Some(0) {
                return Err(whereat::at!(JxlError::InvalidInput(
                    "empty animation".into()
                )));
            }
            if format.layout().sample() != SampleType::U8
                || !matches!(
                    format.layout().order(),
                    ChannelOrder::Rgbx | ChannelOrder::Bgrx
                )
            {
                JxlEncoder::descriptor_to_layout(&format)?;
            }
            if let Some(limits) = &self.encoder.limits {
                limits
                    .check_dimensions(width, height)
                    .and_then(|()| limits.check_frames(frame_count.unwrap_or(1)))
                    .map_err(|e| whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind())))?;
            }
            self.declaration = Some((width, height, format, frame_count));
            Ok(zencodec::encode::AnimationOutputTiming::AT_FINISH)
        })()
        .map_err(zencodec::CodecError::of)
    }

    fn push_frame(
        &mut self,
        pixels: PixelView<'_>,
        duration: zencodec::animation::FrameDuration,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<zencodec::animation::FrameDuration, Self::Error> {
        let mut timing = self.timing.clone();
        let encoded = timing
            .quantize(duration)
            .map_err(|_| Self::reject(UnsupportedOperation::AnimationTiming))?;
        self.push_frame_exact(pixels, encoded, pulse)?;
        self.timing = timing;
        Ok(encoded)
    }

    fn push_frame_exact(
        &mut self,
        pixels: PixelView<'_>,
        duration: zencodec::animation::FrameDuration,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), Self::Error> {
        let plan = self
            .plan_clock(duration)
            .ok_or_else(|| Self::reject(UnsupportedOperation::AnimationTiming))?;
        self.push_frame_planned(pixels, plan, pulse)
    }

    fn finish(
        self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<EncodeOutput, At<zencodec::CodecError>> {
        (move || -> Result<EncodeOutput, At<JxlError>> {
            let combined_stop;
            let active_stop: Option<&dyn Stop> = match (self.encoder.pulse.as_ref(), pulse) {
                (Some(retained), Some(step)) => {
                    combined_stop = zencodec::how_far::WithStop::borrowed(step, retained);
                    Some(&combined_stop)
                }
                (Some(retained), None) => Some(retained),
                (None, Some(step)) => Some(step),
                (None, None) => None,
            };
            if let Some(stop) = active_stop {
                stop.check()
                    .map_err(|e| whereat::at!(JxlError::Cancelled(e)))?;
            }
            if let Some((_, _, _, Some(count))) = &self.declaration
                && self.frames.len() != *count as usize
            {
                return Err(whereat::at!(JxlError::InvalidInput(
                    "animation frame count differs from the declaration".into()
                )));
            }

            // Calling `finish()` before any frames were pushed is an
            // out-of-sequence call, not a bad parameter value.
            let layout = self
                .layout
                .ok_or_else(|| whereat::at!(JxlError::InvalidState("no frames pushed".into())))?;

            let animation = AnimationParams {
                tps_numerator: self.tps_numerator,
                tps_denominator: self.tps_denominator,
                num_loops: self.loop_count.unwrap_or(0),
                ..AnimationParams::default()
            };

            let anim_frames: Vec<AnimationFrame<'_>> = self
                .pixel_data
                .iter()
                .zip(&self.frames)
                .map(|(data, &duration)| AnimationFrame::new(data, duration))
                .collect();

            // Subtract already-retained frame buffers from the caller's
            // memory cap before forwarding remaining headroom to jxl-encoder.
            let mut remaining_limits = self.encoder.limits;
            if let Some(limits) = &mut remaining_limits
                && let Some(bytes) = limits.max_memory_bytes
            {
                limits.max_memory_bytes = Some(bytes.saturating_sub(self.accumulated_bytes));
            }
            let jxl_limits = to_jxl_encode_limits(&remaining_limits);

            let carrier = self.encoder.resolve_jxl_color(layout)?;
            let icc = match &carrier {
                JxlColorCarrier::Icc(icc) => Some(icc.as_ref()),
                _ => None,
            };
            let hdr = self.encoder.metadata.as_ref().map_or_else(
                || self.encoder.pixels_hdr.clone(),
                |meta| {
                    HdrMetadata::new(
                        meta.content_light_level
                            .or(self.encoder.pixels_hdr.content_light_level),
                        meta.mastering_display.or(self.encoder.pixels_hdr.mastering),
                    )
                },
            );
            let (hdr_bytes, hdr_len) = crate::hdr::encode(hdr.clone()).ok_or_else(|| {
                whereat::at!(JxlError::InvalidInput(
                    "HDR mastering display is outside the hCdR grid".into()
                ))
            })?;
            let jxl_meta = self
                .encoder
                .build_jxl_metadata(icc, &hdr_bytes[..hdr_len], hdr);

            let total_pixels = (u64::from(self.width) * u64::from(self.height))
                .saturating_mul(self.frames.len() as u64);
            let mode = self
                .encoder
                .mode
                .for_pixels(self.encoder.effort_request, total_pixels);
            let encode_req =
                |req: jxl_encoder::EncodeRequest<'_>| -> Result<Vec<u8>, At<JxlError>> {
                    let req = if let JxlColorCarrier::Native(encoding) = &carrier {
                        req.with_color_encoding(encoding.clone())
                    } else {
                        req
                    };
                    let req = req.with_metadata(&jxl_meta);
                    let req = if let Some(ref lim) = jxl_limits {
                        req.with_limits(lim)
                    } else {
                        req
                    };
                    let req = if let Some(stop) = active_stop {
                        req.with_stop(stop)
                    } else {
                        req
                    };
                    req.encode_animation(&animation, &anim_frames)
                        .map_err_at(JxlError::Encode)
                };
            let encoded = match mode.as_ref() {
                JxlEncMode::Lossy(cfg) => {
                    encode_req(cfg.encode_request(self.width, self.height, layout))?
                }
                JxlEncMode::Lossless(cfg) => {
                    encode_req(cfg.encode_request(self.width, self.height, layout))?
                }
            };

            let encoded = self.encoder.maybe_attach_gain_map(encoded)?;
            self.encoder.check_encoded_output_size(&encoded)?;

            Ok(EncodeOutput::new(encoded, ImageFormat::Jxl)
                .with_mime_type("image/jxl")
                .with_extension("jxl"))
        })()
        .map_err(zencodec::CodecError::of)
    }
}
