use super::*;

/// Probe JXL metadata without decoding pixels.
///
/// Uses restrictive decoder limits to bound CPU/memory cost on untrusted input.
/// The probe only needs to parse the file header and ICC profile; it does not
/// decode any frame data. Tighter limits prevent malformed inputs from causing
/// excessive entropy table construction or large ICC allocations.
///
/// Reports the orientation-adjusted (display) geometry, matching the default
/// [`decode`] behavior: [`JxlInfo::width`]/[`height`](JxlInfo::height) are the
/// display dimensions and [`JxlInfo::orientation`] is `1` (Identity), while
/// [`JxlInfo::coded_width`]/[`coded_height`](JxlInfo::coded_height) and
/// [`JxlInfo::intrinsic_orientation`] surface the stored values.
pub fn probe(data: &[u8]) -> Result<JxlInfo, At<JxlError>> {
    probe_output(data, true, None, None).map(|(info, _)| info)
}

/// Probe primary-still metadata at the chosen codestream level without decoding pixels.
///
/// Retains the header-only resource bounds and orientation behavior of [`probe`].
/// Animated inputs remain subject to Level 5, even when Level 10 is selected.
pub fn probe_still_with_level(
    data: &[u8],
    level: JxlCodestreamLevel,
) -> Result<JxlInfo, At<JxlError>> {
    let admission = HeaderAdmission {
        mode: CodestreamAdmission::Still(level),
        limits: None,
        orientation: OrientationHint::Correct,
    };
    probe_output(data, true, Some(admission), None).map(|(info, _)| info)
}

/// Probe JXL metadata with explicit control over orientation reporting.
///
/// When `adjust_orientation` is `true` (the default [`probe`] behavior) the
/// reported `width`/`height` are the display dimensions and `orientation` is
/// Identity. When `false`, the reported `width`/`height` are the stored (coded)
/// dimensions and `orientation` equals the intrinsic EXIF orientation — the
/// "Preserve" contract, used by the zencodec adapter to surface stored pixels.
///
/// `coded_width`/`coded_height` and `intrinsic_orientation` are populated the
/// same way in both modes (always the stored values).
pub(crate) fn probe_output(
    data: &[u8],
    adjust_orientation: bool,
    admission: Option<HeaderAdmission<'_>>,
    stop: Option<alloc::sync::Arc<dyn enough::Stop>>,
) -> Result<(JxlInfo, PixelFormat), At<JxlError>> {
    probe_output_with_cms(
        data,
        adjust_orientation,
        admission,
        stop,
        &CmsProvider::Default,
    )
}

pub(crate) fn probe_output_with_cms(
    data: &[u8],
    adjust_orientation: bool,
    admission: Option<HeaderAdmission<'_>>,
    stop: Option<alloc::sync::Arc<dyn enough::Stop>>,
    cms: &CmsProvider,
) -> Result<(JxlInfo, PixelFormat), At<JxlError>> {
    let (info, spec, _) =
        probe_output_with_cms_and_loops(data, adjust_orientation, admission, stop, cms)?;
    Ok((info, spec))
}

pub(crate) fn probe_output_with_cms_and_loops(
    data: &[u8],
    adjust_orientation: bool,
    admission: Option<HeaderAdmission<'_>>,
    stop: Option<alloc::sync::Arc<dyn enough::Stop>>,
    cms: &CmsProvider,
) -> Result<(JxlInfo, PixelFormat, Option<u32>), At<JxlError>> {
    let make_options = || {
        let mut options = JxlDecoderOptions::default().with_adjust_orientation(adjust_orientation);
        cms.apply(&mut options);
        // Only header parsing is needed. Bound header and ICC allocations.
        // 16 MiB ICC matches inventory and admits large valid embedded profiles.
        options
            .limits_mut()
            .set_max_icc_size(Some(16 << 20))
            .set_max_memory_bytes(Some(64 << 20))
            .set_max_tree_size(Some(1 << 16))
            .set_max_patches(Some(0))
            .set_max_spline_points(Some(0));
        if let Some(stop) = &stop {
            options = options.with_stop(stop.clone());
        }
        options
    };
    let mut input = data;
    let mut decoder = read_header(&mut input, make_options, admission)?;
    let loop_count = decoder.basic_info().animation.as_ref().map(|a| a.num_loops);
    let meta = configure_decoder_header(&mut decoder, &[], None, cms.has_cms(), false)?;
    let spec = meta.spec.clone();
    let hdr = hdr_metadata(data, meta.intensity_target);
    let (exif, xmp) = probe_container_metadata(data, &mut decoder, make_options, admission)?;
    Ok((meta.into_jxl_info(hdr, exif, xmp), spec, loop_count))
}

/// Same 16 MiB ceiling used by `zenjxl-decoder` for raw and `brob` metadata boxes.
const MAX_PROBE_METADATA_BOX: usize = 16 * 1024 * 1024;

/// Walk top-level ISOBMFF boxes after the first codestream box (`jxlc`/`jxlp`)
/// without decoding pixels or scanning codestream payloads.
///
/// Returns `(trailing_exif, trailing_xmp, has_trailing_brob)` using last-box-wins
/// precedence matching `decode()`.
fn scan_trailing_raw_metadata_boxes(data: &[u8]) -> (Option<Vec<u8>>, Option<Vec<u8>>, bool) {
    let Some(mut boxes) = data.strip_prefix(b"\0\0\0\x0cJXL \r\n\x87\n") else {
        return (None, None, false);
    };
    let mut seen_codestream = false;
    let mut exif = None;
    let mut xmp = None;
    let mut has_trailing_brob = false;

    while let Some((head, _)) = boxes.split_first_chunk::<8>() {
        let size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
        let box_type = [head[4], head[5], head[6], head[7]];
        let (len, header) = match size {
            0 => (boxes.len(), 8),
            1 => {
                let Some(extended) = boxes.get(8..).and_then(|rest| rest.first_chunk::<8>()) else {
                    break;
                };
                let Ok(len) = usize::try_from(u64::from_be_bytes(*extended)) else {
                    break;
                };
                (len, 16)
            }
            n => (n as usize, 8),
        };
        if len < header {
            break;
        }
        let Some(payload) = boxes.get(header..len) else {
            break;
        };
        if matches!(&box_type, b"jxlc" | b"jxlp") {
            seen_codestream = true;
        } else if seen_codestream {
            match &box_type {
                // Match `zenjxl-decoder`'s `strip_exif_offset`: drop the 4-byte
                // ISO 18181-2 TIFF-header offset prefix.
                b"Exif" if payload.len() >= 4 && payload.len() <= MAX_PROBE_METADATA_BOX => {
                    exif = Some(payload[4..].to_vec());
                }
                b"xml " if payload.len() <= MAX_PROBE_METADATA_BOX => {
                    xmp = Some(payload.to_vec());
                }
                b"brob"
                    if payload.len() >= 4
                        && payload.len() <= MAX_PROBE_METADATA_BOX
                        && matches!(&payload[..4], b"Exif" | b"xml ") =>
                {
                    has_trailing_brob = true;
                }
                _ => {}
            }
        }
        let Some(rest) = boxes.get(len..) else {
            break;
        };
        boxes = rest;
    }

    (exif, xmp, has_trailing_brob)
}

/// Extract container EXIF and XMP metadata during [`probe`] without decoding pixels.
///
/// Leading boxes (including leading `brob`-compressed boxes) were already parsed
/// by `read_header`. Trailing uncompressed `Exif`/`xml ` boxes are extracted via
/// an O(boxes) top-level box walk; trailing `brob(Exif|xml )` falls back to the
/// zero-pixel `scan_frames_only` pass so decompression and last-box precedence
/// match `decode()`.
#[allow(clippy::type_complexity)]
fn probe_container_metadata(
    data: &[u8],
    decoder: &mut JxlDecoder<WithImageInfo>,
    make_options: impl Fn() -> JxlDecoderOptions,
    admission: Option<HeaderAdmission<'_>>,
) -> Result<(Option<Vec<u8>>, Option<Vec<u8>>), At<JxlError>> {
    let mut exif = decoder.take_exif();
    let mut xmp = decoder.take_xmp();
    let (trailing_exif, trailing_xmp, has_trailing_brob) = scan_trailing_raw_metadata_boxes(data);
    if has_trailing_brob {
        let mut input = data;
        match read_header(
            &mut input,
            || make_options().with_scan_frames_only(true),
            admission,
        )
        .and_then(|decoder| scan_trailing_frames(input, decoder, None))
        {
            Ok((_, ex, xm, _)) => {
                exif = ex.or(exif);
                xmp = xm.or(xmp);
            }
            // Preserve valid header probe if trailing framing is incomplete or
            // malformed; still propagate cancellation and resource limits.
            Err(error) if matches!(error.error(), JxlError::UnexpectedEof(_)) => {}
            Err(error)
                if matches!(error.error(), JxlError::Decode(inner)
                if matches!(
                    inner.kind(),
                    jxl::api::ErrorClass::InvalidBitstream
                        | jxl::api::ErrorClass::Unsupported
                )) => {}
            Err(error) => return Err(error),
        }
    } else {
        if let Some(ex) = trailing_exif {
            exif = Some(ex);
        }
        if let Some(xm) = trailing_xmp {
            xmp = Some(xm);
        }
    }
    Ok((exif, xmp))
}

/// Decode JXL to pixels.
///
/// `preferred` is a ranked list of desired output formats. The decoder picks
/// the first it can produce without lossy conversion. Pass `&[]` for the
/// decoder's native format.
pub fn decode(
    data: &[u8],
    limits: Option<&JxlLimits>,
    preferred: &[PixelFormat],
) -> Result<JxlDecodeOutput, At<JxlError>> {
    decode_with_parallel(data, limits, preferred, None)
}

/// Decode a JXL image with explicit parallel control.
///
/// `parallel` overrides the decoder's default threading behavior:
/// - `Some(true)` = enable parallel decoding
/// - `Some(false)` = force single-threaded decoding
/// - `None` = use decoder default (parallel when `threads` feature is enabled)
pub fn decode_with_parallel(
    data: &[u8],
    limits: Option<&JxlLimits>,
    preferred: &[PixelFormat],
    parallel: Option<bool>,
) -> Result<JxlDecodeOutput, At<JxlError>> {
    decode_with_options(data, limits, preferred, parallel, None)
}

/// Decode a JXL image with explicit parallel control and optional stop token.
///
/// `parallel` overrides the decoder's default threading behavior:
/// - `Some(true)` = enable parallel decoding
/// - `Some(false)` = force single-threaded decoding
/// - `None` = use decoder default (parallel when `threads` feature is enabled)
///
/// `stop` provides cooperative cancellation — the decoder checks the token
/// periodically and aborts early if signalled.
///
/// Orientation is adjusted (display geometry, Identity residual), matching the
/// JXL decoder default. The zencodec adapter calls
/// `decode_with_options_oriented` directly when it needs the un-baked
/// (Preserve) path.
pub fn decode_with_options(
    data: &[u8],
    limits: Option<&JxlLimits>,
    preferred: &[PixelFormat],
    parallel: Option<bool>,
    stop: Option<alloc::sync::Arc<dyn enough::Stop>>,
) -> Result<JxlDecodeOutput, At<JxlError>> {
    decode_with_options_oriented(
        data,
        limits,
        preferred,
        parallel,
        stop,
        true,
        false,
        zencodec::resources::AllocPreference::CodecDefault,
    )
}

/// Decode a JXL image with explicit orientation-adjustment control.
///
/// `adjust_orientation` mirrors [`jxl::api::JxlDecoderOptions::adjust_orientation`]:
/// - `true` (the [`decode_with_options`] default): the decoder bakes the stored
///   orientation into the output pixels — emitted geometry is the display size
///   and the reported residual [`JxlInfo::orientation`] is Identity.
/// - `false`: pixels are emitted in their stored orientation — emitted geometry
///   equals the coded size and [`JxlInfo::orientation`] surfaces the intrinsic
///   EXIF orientation for a later stage to bake.
///
/// In both modes [`JxlInfo::coded_width`]/[`coded_height`](JxlInfo::coded_height)
/// and [`JxlInfo::intrinsic_orientation`] report the stored values.
///
/// `reject_progressive` mirrors [`jxl::api::JxlDecoderOptions::reject_progressive`]:
/// when `true`, the decoder errors at the first progressive frame header
/// (multi-pass or LF frame) instead of decoding it, surfaced here as
/// [`JxlError::ProgressiveRejected`]. The header-only probe never decodes a
/// frame, so this gate only matters on the decode path.
///
/// `alloc_pref` is the [`AllocPreference`](zencodec::resources::AllocPreference) for the
/// one untrusted-sized allocation the wrapper owns — the full-image output
/// buffer, sized from the decoded header dimensions. Its site default is
/// *fallible* (a forged header demanding gigabytes yields a graceful
/// [`JxlError::OutOfMemory`] instead of aborting); `Fallible`/`Infallible`
/// override it, `CodecDefault` keeps it. The public `decode*` entry points pass
/// `CodecDefault` (behaviour unchanged); the zencodec adapter forwards the
/// caller's `ResourceLimits::prefer_fallible_allocations`. The heavy
/// VarDCT/modular pass buffers are allocated inside `zenjxl-decoder` and lie
/// beyond this preference.
#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_with_options_oriented(
    data: &[u8],
    limits: Option<&JxlLimits>,
    preferred: &[PixelFormat],
    parallel: Option<bool>,
    stop: Option<alloc::sync::Arc<dyn enough::Stop>>,
    adjust_orientation: bool,
    reject_progressive: bool,
    alloc_pref: zencodec::resources::AllocPreference,
) -> Result<JxlDecodeOutput, At<JxlError>> {
    decode_with_still_admission(
        data,
        limits,
        preferred,
        parallel,
        stop,
        adjust_orientation,
        reject_progressive,
        alloc_pref,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_with_still_admission(
    data: &[u8],
    limits: Option<&JxlLimits>,
    preferred: &[PixelFormat],
    parallel: Option<bool>,
    stop: Option<alloc::sync::Arc<dyn enough::Stop>>,
    adjust_orientation: bool,
    reject_progressive: bool,
    alloc_pref: zencodec::resources::AllocPreference,
    admission: Option<HeaderAdmission<'_>>,
) -> Result<JxlDecodeOutput, At<JxlError>> {
    decode_with_still_admission_and_cms(
        data,
        limits,
        preferred,
        parallel,
        stop,
        None,
        adjust_orientation,
        reject_progressive,
        alloc_pref,
        admission,
        &CmsProvider::Default,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_with_still_admission_and_cms(
    data: &[u8],
    limits: Option<&JxlLimits>,
    preferred: &[PixelFormat],
    parallel: Option<bool>,
    stop: Option<alloc::sync::Arc<dyn enough::Stop>>,
    step_stop: Option<&dyn enough::Stop>,
    adjust_orientation: bool,
    reject_progressive: bool,
    alloc_pref: zencodec::resources::AllocPreference,
    admission: Option<HeaderAdmission<'_>>,
    cms: &CmsProvider,
) -> Result<JxlDecodeOutput, At<JxlError>> {
    let make_options = || {
        let mut options = JxlDecoderOptions::default()
            .with_adjust_orientation(adjust_orientation)
            .with_reject_progressive(reject_progressive);
        cms.apply(&mut options);
        if let Some(p) = parallel {
            options = options.with_parallel(p);
        }
        if admission.is_none()
            && let Some(lim) = limits
        {
            if let Some(max_px) = lim.max_pixels {
                // Saturate on 32-bit targets instead of truncating a high limit.
                options
                    .limits_mut()
                    .set_max_pixels(Some(usize::try_from(max_px).unwrap_or(usize::MAX)));
            }
            if let Some(max_mem) = lim.max_memory_bytes {
                options.limits_mut().set_max_memory_bytes(Some(max_mem));
            }
        }
        if let Some(stop) = &stop {
            options = options.with_stop(stop.clone());
        }
        options
    };
    // Phase 1: parse header
    let mut input = data;
    let base_opts = make_options();
    let trailing_options = JxlDecoderOptions::default()
        .with_scan_frames_only(true)
        .with_limits(base_opts.limits().clone())
        .with_pulse(base_opts.pulse().clone())
        .with_adjust_orientation(base_opts.adjust_orientation());
    let (decoder, meta) = read_decode_header(
        &mut input,
        make_options,
        admission,
        step_stop,
        preferred,
        limits,
        cms.has_cms(),
    )?;

    // Phase 2 & 3: frame info + decode pixels.
    let (buf, final_decoder) =
        decode_frame_to_storage(decoder, &mut input, &meta, alloc_pref, step_stop, None)?;

    // Phase 4: trailing boxes, clamping, pixel adoption.
    finish_decoded_frame(
        final_decoder,
        &mut input,
        Some((data, trailing_options)),
        buf,
        meta,
        stop.as_deref(),
        step_stop,
    )
}

pub(crate) fn read_decode_header(
    input: &mut &[u8],
    make_options: impl Fn() -> JxlDecoderOptions,
    admission: Option<HeaderAdmission<'_>>,
    stop: Option<&dyn enough::Stop>,
    preferred: &[PixelFormat],
    limits: Option<&JxlLimits>,
    has_cms: bool,
) -> Result<(JxlDecoder<WithImageInfo>, DecodedHeaderMeta), At<JxlError>> {
    let original = *input;
    let mut decoder = read_header_with_stop(input, &make_options, admission, stop)?;
    let mut meta = configure_decoder_header(&mut decoder, preferred, limits, has_cms, true)?;
    if let Some(rule) = admission
        && rule.mode.level() == JxlCodestreamLevel::Level10
        && !meta.has_animation
        && let Some(caller_limits) = rule.limits
        && let Some(budget) = caller_limits.max_memory_bytes
    {
        // The wrapper allocates and holds the destination while the native
        // decoder works. Its tracker cannot see that allocation. Open the
        // pixel pass with the remaining budget once output geometry is known.
        let output_bytes = meta.buf_size as u64;
        caller_limits
            .check_memory(output_bytes.saturating_add(1))
            .map_err(limit_error)?;
        let native_budget = budget - output_bytes;
        drop((decoder, meta));
        *input = original;
        decoder = read_header_with_stop(
            input,
            || {
                let mut options = make_options();
                let limits = options.limits_mut();
                limits.set_max_memory_bytes(Some(
                    limits
                        .max_memory_bytes()
                        .unwrap_or(native_budget)
                        .min(native_budget),
                ));
                options
            },
            admission,
            stop,
        )?;
        meta = configure_decoder_header(&mut decoder, preferred, limits, has_cms, true)?;
    }
    Ok((decoder, meta))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_frame_to_storage(
    decoder: JxlDecoder<WithImageInfo>,
    input: &mut &[u8],
    meta: &DecodedHeaderMeta,
    alloc_pref: zencodec::resources::AllocPreference,
    step_stop: Option<&dyn enough::Stop>,
    decode_pulse: Option<&dyn zencodec::Pulse>,
) -> Result<(PixelStorage, JxlDecoder<WithImageInfo>), At<JxlError>> {
    // Frame info
    let result = match (decode_pulse, step_stop) {
        (Some(p), _) => decoder.process_with_pulse(input, p),
        (None, Some(s)) => decoder.process_with_pulse(input, &jxl::api::StopOnly::borrowed(s)),
        (None, None) => decoder.process(input),
    }
    .map_err(|e| e.map_error(map_err))?;
    let decoder = match result {
        ProcessingResult::Complete { result } => result,
        ProcessingResult::NeedsMoreInput { .. } => {
            return Err(whereat::at!(JxlError::UnexpectedEof(
                "JXL: insufficient data for frame".into(),
            )));
        }
    };
    if let Some(p) = decode_pulse
        && p.may_report()
    {
        let (units, is_last) = decoder.frame_work_units();
        let total = if is_last {
            zencodec::how_far::Total::Exact(units)
        } else {
            zencodec::how_far::Total::Estimated(units)
        };
        let _ = p.set_total(total);
    }

    // Decode pixels.
    // The output buffer is sized straight from the (untrusted) header
    // dimensions, so it honors `alloc_pref` with a *fallible* site default.
    let mut buf = alloc_pixel_storage(meta.chosen.channel_type, alloc_pref, meta.buf_size)?;

    let output = JxlOutputBuffer::new(buf.as_bytes_mut(), meta.height as usize, meta.bytes_per_row);
    let result = match (decode_pulse, step_stop) {
        (Some(p), _) => decoder.process_with_pulse(input, &mut [output], p),
        (None, Some(s)) => {
            decoder.process_with_pulse(input, &mut [output], &jxl::api::StopOnly::borrowed(s))
        }
        (None, None) => decoder.process(input, &mut [output]),
    }
    .map_err(|e| e.map_error(map_err))?;
    let final_decoder = match result {
        ProcessingResult::Complete { result } => result,
        ProcessingResult::NeedsMoreInput { .. } => {
            return Err(whereat::at!(JxlError::UnexpectedEof(
                "JXL: insufficient data for pixels".into(),
            )));
        }
    };
    Ok((buf, final_decoder))
}

type TrailingBoxes = (
    Option<jxl::api::GainMapBundle>,
    Option<Vec<u8>>,
    Option<Vec<u8>>,
    Option<Vec<u8>>,
);

/// Read an animation's trailing metadata without decoding later frames.
/// The scan carries the same configured limits and cancellation token as the
/// first-frame decode. The caller preserves the decoded first frame if later
/// framing is malformed; cancellation and resource failures remain errors.
fn scan_trailing_boxes(
    data: &[u8],
    options: JxlDecoderOptions,
    step_stop: Option<&dyn enough::Stop>,
) -> Result<TrailingBoxes, At<JxlError>> {
    use jxl::api::states;
    let mut input = data;
    let decoder = JxlDecoder::<states::Initialized>::new(options);
    let init_res = match step_stop {
        Some(s) => decoder.process_with_pulse(&mut input, &jxl::api::StopOnly::borrowed(s)),
        None => decoder.process(&mut input),
    }
    .map_err(|e| e.map_error(map_err))?;
    let ProcessingResult::Complete { result: decoder } = init_res else {
        return Err(whereat::at!(JxlError::UnexpectedEof(
            "animation metadata header".into()
        )));
    };
    scan_trailing_frames(input, decoder, step_stop)
}

fn scan_trailing_frames(
    mut input: &[u8],
    mut decoder: JxlDecoder<WithImageInfo>,
    step_stop: Option<&dyn enough::Stop>,
) -> Result<TrailingBoxes, At<JxlError>> {
    while decoder.has_more_frames() {
        let frame_res = match step_stop {
            Some(s) => decoder.process_with_pulse(&mut input, &jxl::api::StopOnly::borrowed(s)),
            None => decoder.process(&mut input),
        }
        .map_err(|e| e.map_error(map_err))?;
        let ProcessingResult::Complete { result: with_frame } = frame_res else {
            return Err(whereat::at!(JxlError::UnexpectedEof(
                "animation frame header".into()
            )));
        };
        let skip_res = match step_stop {
            Some(s) => {
                with_frame.skip_frame_with_pulse(&mut input, &jxl::api::StopOnly::borrowed(s))
            }
            None => with_frame.skip_frame(&mut input),
        }
        .map_err(|e| e.map_error(map_err))?;
        let ProcessingResult::Complete { result } = skip_res else {
            return Err(whereat::at!(JxlError::UnexpectedEof(
                "animation frame sections".into()
            )));
        };
        decoder = result;
    }
    let (mut gm, mut ex, mut xm, mut hcdr) = (
        decoder.take_gain_map(),
        decoder.take_exif(),
        decoder.take_xmp(),
        decoder.take_hcdr(),
    );
    let drain_res = match step_stop {
        Some(s) => decoder.process_with_pulse(&mut input, &jxl::api::StopOnly::borrowed(s)),
        None => decoder.process(&mut input),
    }
    .map_err(|e| e.map_error(map_err))?;
    match drain_res {
        ProcessingResult::Complete { result: mut d } => {
            gm = d.take_gain_map().or(gm);
            ex = d.take_exif().or(ex);
            xm = d.take_xmp().or(xm);
            hcdr = hcdr.or_else(|| d.take_hcdr());
        }
        ProcessingResult::NeedsMoreInput {
            fallback: mut d, ..
        } => {
            gm = d.take_gain_map().or(gm);
            ex = d.take_exif().or(ex);
            xm = d.take_xmp().or(xm);
            hcdr = hcdr.or_else(|| d.take_hcdr());
        }
    }
    Ok((gm, ex, xm, hcdr))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_decoded_frame(
    mut final_decoder: JxlDecoder<WithImageInfo>,
    input: &mut &[u8],
    trailing_scan: Option<(&[u8], JxlDecoderOptions)>,
    mut buf: PixelStorage,
    meta: DecodedHeaderMeta,
    stop: Option<&dyn enough::Stop>,
    step_stop: Option<&dyn enough::Stop>,
) -> Result<JxlDecodeOutput, At<JxlError>> {
    // Container boxes after the last codestream box (`Exif`, `xml `, `jhgm`, `hCdR`)
    // are parsed only when the box parser is polled again, which the pixel
    // pass does just sometimes (zenjxl#22). Take what is already parsed, then
    // poll once more so the rest of the input is parsed. A trailing box that
    // fails to parse ends the walk without failing an image that decoded,
    // while still propagating stop and configured limit errors.
    let mut gain_map = final_decoder.take_gain_map();
    let mut exif = final_decoder.take_exif();
    let mut xmp = final_decoder.take_xmp();
    let mut hcdr = final_decoder.take_hcdr();
    macro_rules! merge_trailing {
        ($d:expr) => {{
            let mut d = $d;
            gain_map = d.take_gain_map().or(gain_map.take());
            exif = d.take_exif().or(exif.take());
            xmp = d.take_xmp().or(xmp.take());
            hcdr = hcdr.take().or_else(|| d.take_hcdr());
        }};
    }
    if final_decoder.has_more_frames()
        && let Some((full_data, trailing_options)) = trailing_scan
    {
        // A one-shot decode of an animation stops after its first frame, so
        // the boxes after the codestream are further off. Find them with a
        // header-only scan of the whole file (no pixel buffers).
        match scan_trailing_boxes(full_data, trailing_options, step_stop) {
            Ok((gm, ex, xm, hc)) => {
                gain_map = gm.or(gain_map.take());
                exif = ex.or(exif.take());
                xmp = xm.or(xmp.take());
                hcdr = hcdr.take().or(hc);
            }
            // One-shot decode has already produced its first frame. Preserve
            // that result when later frames are incomplete or unsupported.
            // Resource failures, cancellation and internal errors propagate.
            Err(error) if matches!(error.error(), JxlError::UnexpectedEof(_)) => {}
            Err(error)
                if matches!(error.error(), JxlError::Decode(inner)
                if matches!(
                    inner.kind(),
                    jxl::api::ErrorClass::InvalidBitstream
                        | jxl::api::ErrorClass::Unsupported
                )) => {}
            Err(error) => return Err(error),
        }
    } else {
        let trailing = match step_stop {
            Some(s) => final_decoder.process_with_pulse(input, &jxl::api::StopOnly::borrowed(s)),
            None => final_decoder.process(input),
        };
        match trailing {
            Ok(ProcessingResult::Complete { result }) => merge_trailing!(result),
            Ok(ProcessingResult::NeedsMoreInput { fallback, .. }) => merge_trailing!(fallback),
            Err(error)
                if error.error().stop_reason().is_some()
                    || error.error().kind() == jxl::api::ErrorClass::LimitExceeded =>
            {
                return Err(error.map_error(map_err));
            }
            Err(_) => {}
        }
    }

    // Clamp f32 output to [0.0, 1.0] for SDR / BT.709 content.
    // Lossy JXL can produce values slightly outside range as compression artifacts.
    // HDR (PQ/HLG) and wide gamut (BT.2020/P3) content is left unclamped.
    // When CICP is absent (ICC-only images), we don't know the gamut — don't clamp.
    let hdr = hdr_metadata_from_raw(hcdr.as_deref(), meta.intensity_target);
    if meta.should_clamp_f32(&hdr) {
        clamp_f32_buf(buf.as_bytes_mut());
    }

    let mut pixels = adopt_pixels(
        buf,
        meta.width,
        meta.height,
        meta.bytes_per_row,
        meta.spec.clone(),
    )?
    .with_origin(meta.origin.clone())
    .with_hdr(hdr.clone());
    measure_integer_depth(&mut pixels);

    if let Some(stop) = stop {
        stop.check()
            .map_err(|reason| whereat::at!(JxlError::Cancelled(reason)))?;
    }
    if let Some(step) = step_stop {
        step.check()
            .map_err(|reason| whereat::at!(JxlError::Cancelled(reason)))?;
    }

    Ok(JxlDecodeOutput {
        pixels,
        info: meta.into_jxl_info(hdr, exif, xmp),
        gain_map,
    })
}

impl ChosenFormat {
    pub(crate) fn image_spec(&self, profile: &JxlColorProfile, alpha: AlphaMode) -> PixelFormat {
        let order = match self.color_type {
            JxlColorType::Grayscale => ChannelOrder::Gray,
            JxlColorType::GrayscaleAlpha => ChannelOrder::GrayAlpha,
            JxlColorType::Rgb => ChannelOrder::Rgb,
            JxlColorType::Rgba => ChannelOrder::Rgba,
            JxlColorType::Bgr => ChannelOrder::Bgr,
            JxlColorType::Bgra => ChannelOrder::Bgra,
            JxlColorType::Cmyk => ChannelOrder::CmykInverted,
        };
        output_spec(SampleLayout::new(self.channel_type, order), profile, alpha)
    }
}

pub(crate) fn output_alpha(info: &jxl::api::JxlBasicInfo) -> AlphaMode {
    match info
        .extra_channels
        .iter()
        .find(|ec| ec.ec_type == ExtraChannel::Alpha)
    {
        Some(ec) if ec.alpha_associated => AlphaMode::Premultiplied,
        Some(_) => AlphaMode::Straight,
        None => AlphaMode::Opaque,
    }
}

fn output_transfer(transfer: &JxlTransferFunction) -> Transfer {
    match transfer {
        JxlTransferFunction::BT709 => Transfer::Bt709,
        JxlTransferFunction::SRGB => Transfer::Srgb,
        JxlTransferFunction::Linear => Transfer::Linear,
        JxlTransferFunction::PQ => Transfer::Pq,
        JxlTransferFunction::HLG => Transfer::Hlg(zenpixels::HlgMode::Scene),
        JxlTransferFunction::DCI => Transfer::Gamma(Gamma::DCI_2_6),
        JxlTransferFunction::Gamma(gamma) => {
            Gamma::from_encoding_gamma(*gamma).map_or(Transfer::Unknown, Transfer::Gamma)
        }
    }
}

pub(super) fn output_rgb_space(
    chromaticities: Option<(&JxlPrimaries, &JxlWhitePoint)>,
    transfer: Transfer,
    alpha: AlphaMode,
) -> ColorSpace {
    let primaries = match chromaticities {
        Some((JxlPrimaries::SRGB, JxlWhitePoint::D65)) => Primaries::Bt709,
        Some((JxlPrimaries::BT2100, JxlWhitePoint::D65)) => Primaries::Bt2020,
        Some((JxlPrimaries::P3, JxlWhitePoint::D65)) => Primaries::DisplayP3,
        Some((JxlPrimaries::P3, JxlWhitePoint::DCI)) => Primaries::DciP3,
        Some((primaries, white)) => {
            let [r, g, b] = primaries.to_xy_coords();
            if let Some(custom) = CustomPrimaries::new(r, g, b, white.to_xy_coords()) {
                return ColorSpace::rgb_custom(custom, transfer, SignalRange::Full, alpha, None);
            }
            Primaries::Unknown
        }
        None => Primaries::Unknown,
    };
    ColorSpace::rgb(primaries, transfer, SignalRange::Full, alpha, None)
}

pub(crate) fn output_spec(
    layout: SampleLayout,
    profile: &JxlColorProfile,
    alpha: AlphaMode,
) -> PixelFormat {
    let order = layout.order();
    let alpha = if order.has_alpha_slot() {
        alpha
    } else {
        AlphaMode::None
    };
    let color = match profile {
        JxlColorProfile::Icc(icc) if order.is_cmyk_family() => {
            ColorSpace::cmyk(true, alpha, Some(alloc::sync::Arc::from(icc.as_slice())))
        }
        JxlColorProfile::Icc(icc) => ColorSpace::from_icc(
            alloc::sync::Arc::from(icc.as_slice()),
            alpha,
            RenderingIntent::RelativeColorimetric,
        )
        .unwrap_or(ColorSpace::untagged(order.channels() as u8, alpha)),
        JxlColorProfile::Simple(encoding) => {
            let (chromaticities, transfer) = match encoding {
                JxlColorEncoding::RgbColorSpace {
                    primaries,
                    transfer_function,
                    white_point,
                    ..
                } => (
                    Some((primaries, white_point)),
                    output_transfer(transfer_function),
                ),
                JxlColorEncoding::GrayscaleColorSpace {
                    white_point,
                    transfer_function,
                    ..
                } => (
                    Some((&JxlPrimaries::SRGB, white_point)),
                    output_transfer(transfer_function),
                ),
                JxlColorEncoding::XYB { .. } => (None, Transfer::Unknown),
            };
            if order.is_gray_family() {
                ColorSpace::gray(transfer, SignalRange::Full, alpha, None)
            } else {
                output_rgb_space(chromaticities, transfer, alpha)
            }
        }
    };
    PixelFormat::new(layout, color).unwrap_or_else(|_| {
        PixelFormat::new_const(layout, ColorSpace::untagged(order.channels() as u8, alpha))
    })
}

pub(crate) fn color_origin(
    profile: &JxlColorProfile,
    cicp: Option<(u8, u8, u8, bool)>,
) -> ColorOrigin {
    match profile {
        JxlColorProfile::Icc(bytes) => {
            ColorOrigin::from_icc(alloc::sync::Arc::from(bytes.as_slice()))
        }
        JxlColorProfile::Simple(_) => cicp.map_or_else(ColorOrigin::assumed, |(p, t, m, r)| {
            ColorOrigin::from_cicp(Cicp::new(p, t, m, r))
        }),
    }
}

pub(crate) fn hdr_metadata_from_raw(raw_hcdr: Option<&[u8]>, intensity_target: f32) -> HdrMetadata {
    raw_hcdr.and_then(crate::hdr::decode).unwrap_or_else(|| {
        HdrMetadata::new(
            (intensity_target > 255.0).then(|| {
                zenpixels::ContentLightLevel::new(intensity_target.min(u16::MAX as f32) as u16, 0)
            }),
            None,
        )
    })
}

pub(crate) fn hdr_metadata(data: &[u8], intensity_target: f32) -> HdrMetadata {
    crate::hdr::from_container(data)
        .unwrap_or_else(|| hdr_metadata_from_raw(None, intensity_target))
}

pub(crate) fn alloc_pixel_storage(
    sample: SampleType,
    pref: zencodec::resources::AllocPreference,
    bytes: usize,
) -> Result<PixelStorage, At<JxlError>> {
    PixelStorage::zeroed_bytes(sample, bytes).map_err(|_| {
        if !crate::alloc_util::resolve_fallible(pref, true) {
            let layout = core::alloc::Layout::from_size_align(bytes, sample.min_alignment())
                .expect("pixel capacity overflow");
            alloc::alloc::handle_alloc_error(layout);
        }
        whereat::at!(JxlError::OutOfMemory(alloc::format!(
            "allocating {bytes} pixel bytes"
        )))
    })
}

pub(crate) fn adopt_pixels(
    storage: PixelStorage,
    width: u32,
    height: u32,
    stride: usize,
    spec: PixelFormat,
) -> Result<PixelBuf, At<JxlError>> {
    PixelBuf::from_storage_parts(storage, 0, width, height, stride, spec)
        .map_err(|e| whereat::at!(JxlError::InvalidInput(e.to_string())))
}

pub(crate) fn measure_integer_depth(pixels: &mut PixelBuf) {
    let depth = zenpixels::sample::ExactDepth::measure(&pixels.as_view()).ok();
    pixels.assume_claims(zenpixels::SampleClaims::NONE.with_depth(depth));
}
