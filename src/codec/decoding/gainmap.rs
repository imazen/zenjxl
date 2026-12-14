use super::*;

/// Populate `ImageInfo::gain_map` from a parsed `jhgm` bundle when present,
/// or `GainMapPresence::Absent` when trailer parsing finished without one.
pub(crate) fn apply_gain_map_presence(
    info: ImageInfo,
    bundle: Option<&jxl::api::GainMapBundle>,
    container_finished: bool,
) -> ImageInfo {
    use zencodec::gainmap::GainMapPresence;
    if let Some(gm) = bundle {
        let gm_info = bundle_to_gain_map_info(gm);
        info.with_gain_map(GainMapPresence::Available(Box::new(gm_info)))
    } else if container_finished {
        info.with_gain_map(GainMapPresence::Absent)
    } else {
        info
    }
}

fn bundle_to_gain_map_info(bundle: &jxl::api::GainMapBundle) -> zencodec::gainmap::GainMapInfo {
    use zencodec::gainmap::GainMapInfo;
    let params = zenmeta::gainmap::parse_iso21496_metadata(
        &bundle.metadata,
        zenmeta::gainmap::Iso21496Format::JxlJhgm,
    )
    .unwrap_or_else(|_| {
        zencodec::gainmap::GainMapMetadata::sdr_to_hdr_stops(1.0)
            .expect("1-stop SDR-to-HDR fallback is valid")
    });
    let (width, height, channels) = if let Ok(gm_info) = probe(&bundle.gain_map_codestream) {
        let ch = if gm_info.is_gray { 1u8 } else { 3u8 };
        (gm_info.width, gm_info.height, ch)
    } else {
        (0, 0, 1)
    };
    GainMapInfo::new(params, width, height, channels)
}

/// Convert a jxl-rs [`GainMapBundle`] into a zencodec [`GainMapSource`].
///
/// Parses the ISO 21496-1 binary metadata and probes the gain map
/// codestream for dimensions. Falls back to default metadata / zero
/// dimensions when parsing or probing fails — the raw codestream is
/// still preserved for downstream decode.
fn bundle_to_gain_map_source(bundle: jxl::api::GainMapBundle) -> zencodec::gainmap::GainMapSource {
    let metadata = bundle_to_gain_map_info(&bundle);
    zencodec::gainmap::GainMapSource::new(bundle.gain_map_codestream, ImageFormat::Jxl, metadata)
}

/// Attach `GainMapSource` (and, when `surface_components` is true, the
/// decoded [`zencodec::decode::DecodedGainMap`]) onto [`DecodeDetails`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn attach_gain_map_extras(
    details: &mut DecodeDetails,
    gm: jxl::api::GainMapBundle,
    surface_components: bool,
    native_limits: Option<&JxlLimits>,
    parallel: Option<bool>,
    stop_arc: Option<Arc<dyn Stop>>,
    step_stop: Option<&dyn Stop>,
    alloc_pref: zencodec::resources::AllocPreference,
    cms: &CmsProvider,
) -> Result<(), At<JxlError>> {
    if surface_components {
        let gm_result = decode_with_still_admission_and_cms(
            &gm.gain_map_codestream,
            native_limits,
            &[],
            parallel,
            stop_arc,
            step_stop,
            true,
            false,
            alloc_pref,
            None,
            cms,
        )?;
        let params = zenmeta::gainmap::parse_iso21496_metadata(
            &gm.metadata,
            zenmeta::gainmap::Iso21496Format::JxlJhgm,
        )
        .map_err(|e| whereat::at!(JxlError::MalformedImage(e.to_string())))?;
        let mut source = bundle_to_gain_map_source(gm);
        source.metadata.params = params;
        let mut gm_info = source.metadata.clone();
        let order = gm_result.pixels.format().layout().order();
        let channels = match order {
            zenpixels::ChannelOrder::Gray => 1,
            zenpixels::ChannelOrder::Rgb => 3,
            _ => {
                return Err(whereat::at!(JxlError::MalformedImage(
                    "jhgm: expected gray or RGB gain samples".into()
                )));
            }
        };
        gm_info.bit_depth = gm_result.info.bit_depth.unwrap_or(8);
        let gain_pixels = gm_result
            .pixels
            .relabel_color(zenpixels::ColorSpace::untagged(
                channels,
                zenpixels::AlphaMode::None,
            ))
            .map_err(|e| whereat::at!(JxlError::MalformedImage(e.to_string())))?;
        let gain = zencodec::decode::DecodedGainMap::try_new(gain_pixels, gm_info)
            .map_err(|e| whereat::at!(JxlError::MalformedImage(e.to_string())))?;
        details.extensions.insert(gain);
        details.extensions.insert(source);
    } else {
        details.extensions.insert(bundle_to_gain_map_source(gm));
    }
    Ok(())
}

/// Exact `#![no_std]` `2^stops` in `f32` (bit-exact at integer stops,
/// `< 1e-7` relative error elsewhere).
#[cfg(feature = "reconstruct-hdr")]
pub(crate) fn exp2_f32(stops: f32) -> f32 {
    if !stops.is_finite() {
        return if stops.is_sign_positive() {
            f32::INFINITY
        } else {
            0.0
        };
    }
    if stops >= 128.0 {
        return f32::INFINITY;
    }
    if stops <= -150.0 {
        return 0.0;
    }
    let s = f64::from(stops);
    let mut k = s as i32;
    if f64::from(k) > s {
        k -= 1;
    }
    let f = s - f64::from(k);
    let pow2_k = f64::from_bits(((k + 1023) as u64) << 52);
    if f == 0.0 {
        return pow2_k as f32;
    }
    // Degree-10 Taylor polynomial of exp(f * ln(2)) on f in [0, 1):
    // truncation error <= ln(2)^11 / 11! < 4.5e-10 (< 0.004 f32 ULP).
    let x = f * core::f64::consts::LN_2;
    let p = 1.0
        + x * (1.0
            + x * (0.5
                + x * (1.0 / 6.0
                    + x * (1.0 / 24.0
                        + x * (1.0 / 120.0
                            + x * (1.0 / 720.0
                                + x * (1.0 / 5040.0
                                    + x * (1.0 / 40320.0
                                        + x * (1.0 / 362_880.0 + x * (1.0 / 3_628_800.0))))))))));
    (pow2_k * p) as f32
}

/// Apply a jhgm gain map to the decoded base (`GainMapRender::ReconstructHdr`).
///
/// jhgm bundles come in two directions (ISO 21496-1 headrooms decide):
/// the JXL-typical HDR-base bundle (alternate is SDR) needs nothing — the
/// decoded base already IS the HDR rendition with its own signaling — while
/// an SDR-base bundle (Adobe-style) gets the gain map applied via
/// `zenpixels-convert` (`gainmap` feature) into linear f32 (or f16 when
/// preferred) RGBA.
/// `None` target reconstructs at the gain map's encoded maximum
/// (`alternate_hdr_headroom` is log2 of the alternate/SDR peak ratio).
/// Malformed metadata or an unsupported gain-map form is an error — the
/// caller asked for an HDR rendition, and silently returning SDR would
/// misrepresent the image.
#[cfg(feature = "reconstruct-hdr")]
#[allow(clippy::too_many_arguments)]
pub(crate) fn reconstruct_hdr_base(
    base: zenpixels::PixelBuf,
    mut info: ImageInfo,
    bundle: &jxl::api::GainMapBundle,
    target_headroom: Option<f32>,
    preferred: &[PixelFormat],
    native_limits: Option<&JxlLimits>,
    parallel: Option<bool>,
    stop: &dyn Stop,
    alloc_pref: zencodec::resources::AllocPreference,
    cms: &CmsProvider,
) -> Result<(zenpixels::PixelBuf, ImageInfo), At<JxlError>> {
    use zenpixels_convert::gainmap::{
        GainMapApplier, GainMapApplyConfig, GainMapOrientation, apply_gain_map_with,
        full_reconstruction_headroom_stops,
    };
    use zenpixels_convert::{Accelerators, AsStopReason, ConvertError, ConvertPolicy, StopOnly};

    let white = zenpixels::DiffuseWhite::BT2408;

    // `bundle.metadata` is the raw `jhgm` box bytes the decoder extracted
    // from the JXL container, not a caller-supplied parameter — a parse
    // failure here is image-bytes-origin (malformed embedded metadata),
    // not a caller-request fault.
    let params = zenmeta::gainmap::parse_iso21496_metadata(
        &bundle.metadata,
        zenmeta::gainmap::Iso21496Format::JxlJhgm,
    )
    .map_err(|_| {
        whereat::at!(JxlError::MalformedImage(
            "ReconstructHdr: jhgm ISO 21496-1 metadata failed to parse".into()
        ))
    })?;

    if target_headroom.is_some_and(|target| !target.is_finite() || target <= 0.0) {
        return Err(whereat::at!(JxlError::InvalidInput(
            "ReconstructHdr: target headroom must be positive and finite".into()
        )));
    }
    if params.backward_direction() == Some(true)
        || params.direction() == Some(zencodec::gainmap::GainMapDirection::Reverse)
    {
        let base_linear = exp2_f32(params.base_hdr_headroom().to_f32());
        if target_headroom.is_some_and(|target| target < base_linear) {
            // The lower-display path needs a verified HDR-base EOTF and
            // gain-application basis before accepting the request.
            return Err(whereat::at!(JxlError::UnsupportedOperation(
                UnsupportedOperation::DecodePolicy
            )));
        }
        return Ok((base, info));
    }
    if params.application_space() != zencodec::gainmap::GainMapColorSpace::Base {
        return Err(whereat::at!(JxlError::UnsupportedOperation(
            UnsupportedOperation::PixelFormat
        )));
    }
    if base.format().color().alpha() == zenpixels::AlphaMode::Premultiplied {
        return Err(whereat::at!(JxlError::InvalidInput(
            "ReconstructHdr: gain-map reconstruction requires straight or opaque alpha".into()
        )));
    }

    // SDR-base bundle: decode the gain-map codestream (same resource
    // limits + allocation preference as the base decode) and apply it.
    // `adjust_orientation = true`, `reject_progressive = false` matches
    // `decode_with_options`.
    let gm_result = decode_with_still_admission_and_cms(
        &bundle.gain_map_codestream,
        native_limits,
        &[],
        parallel,
        None,
        Some(stop),
        true,
        false,
        alloc_pref,
        None,
        cms,
    )?;
    let gm_pixels = gm_result.pixels;
    let channels = match (
        gm_pixels.format().layout().order(),
        gm_pixels.format().layout().sample(),
    ) {
        (zenpixels::ChannelOrder::Gray, zenpixels::SampleType::U8) => 1u8,
        (zenpixels::ChannelOrder::Rgb, zenpixels::SampleType::U8) => 3u8,
        _ => {
            return Err(whereat::at!(JxlError::InvalidInput(
                "ReconstructHdr: gain-map codestream must decode to gray8 or rgb8".into()
            )));
        }
    };
    // Gain-map groups require numeric `ColorSpace::Untagged` on the map layer.
    let gm_pixels = gm_pixels
        .relabel_color(zenpixels::ColorSpace::untagged(
            channels,
            zenpixels::AlphaMode::None,
        ))
        .map_err(|e| whereat::at!(JxlError::InvalidInput(e.to_string())))?;

    let base_view = base
        .as_view()
        .with_orientation(zenpixels::Orientation::Identity);
    let gm_view = gm_pixels
        .as_view()
        .with_orientation(zenpixels::Orientation::Identity);
    let registration = if base_view.size() == gm_view.size() {
        zenpixels::GridRegistration::CoSited
    } else {
        zenpixels::GridRegistration::Proportional
    };
    let groups = [zenpixels::PlaneGroupView::new(
        zenpixels::GroupRole::gain_map(params.clone(), None),
        registration,
        gm_view,
    )];
    let dual = zenpixels::ImageView::with_groups(base_view, &groups).map_err(|e| {
        whereat::at!(JxlError::InvalidInput(alloc::format!(
            "ReconstructHdr: invalid dual-layer gain-map view: {e}"
        )))
    })?;

    // Output form: honor an f16 preference; default linear f32 RGBA.
    let wants_f16 = preferred
        .iter()
        .any(|d| d.layout().sample() == zenpixels::SampleType::F16);
    let dst_layout = if wants_f16 {
        zenpixels::SampleLayout::RGBAF16
    } else {
        zenpixels::SampleLayout::RGBAF32
    };
    let dst_alpha = if base.format().layout().order().has_alpha_slot() {
        base.format().color().alpha()
    } else {
        zenpixels::AlphaMode::Straight
    };

    let map_convert_err = |e: whereat::At<ConvertError>| -> At<JxlError> {
        if let Some(reason) = e.error().as_stop_reason() {
            whereat::at!(JxlError::Cancelled(reason))
        } else if matches!(e.error(), ConvertError::AllocationFailed) {
            whereat::at!(JxlError::OutOfMemory(e.to_string()))
        } else {
            whereat::at!(JxlError::InvalidInput(alloc::format!(
                "ReconstructHdr: gain-map apply failed: {e}"
            )))
        }
    };

    let mut config = match target_headroom {
        None => GainMapApplyConfig::alternate_rendition(),
        Some(boost) => GainMapApplyConfig::from_display_boost_linear(boost.max(1.0)),
    }
    .with_orientation(GainMapOrientation::RequireIdentity)
    .with_policy(ConvertPolicy::working_linear().with_accelerators(Accelerators::ALL));

    let dst_color = match base.format().color() {
        zenpixels::ColorSpace::Rgb { primaries, .. }
            if *primaries != zenpixels::Primaries::Unknown =>
        {
            zenpixels::ColorSpace::rgb(
                *primaries,
                zenpixels::Transfer::Linear,
                zenpixels::SignalRange::Full,
                dst_alpha,
                Some(white),
            )
        }
        zenpixels::ColorSpace::RgbCustom { primaries, .. } => {
            zenpixels::ColorSpace::rgb_custom_arc(
                primaries.clone(),
                zenpixels::Transfer::Linear,
                zenpixels::SignalRange::Full,
                dst_alpha,
                Some(white),
            )
        }
        _ => {
            let probe = GainMapApplier::for_view(&dual, &config).map_err(map_convert_err)?;
            probe
                .destination_format()
                .color()
                .clone()
                .with_alpha(dst_alpha)
                .with_diffuse_white(white)
        }
    };
    let dst_spec = PixelFormat::new(dst_layout, dst_color)
        .map_err(|e| whereat::at!(JxlError::InvalidInput(e.to_string())))?;
    config = config.with_destination_format(dst_spec);

    let pulse = StopOnly::borrowed(stop);
    let hdr = apply_gain_map_with(&dual, &config, Some(&pulse)).map_err(map_convert_err)?;

    let capacity = exp2_f32(full_reconstruction_headroom_stops(&params));

    // CTA-861 / H.274 MaxCLL and MaxFALL measure MaxRGB in the output's
    // native primaries. The mastering peak is the nominal alternate-image
    // capacity and is independent of both the measured raster and target.
    use zenpixels_convert::measure::{LightLevelMethod, measure_content_light_level};
    let cll = measure_content_light_level(&hdr.as_view(), white, None, LightLevelMethod::MaxRgb)
        .map_err(|e| whereat::at!(JxlError::InvalidInput(e.to_string())))?;
    let Some(primaries) = hdr.format().color().effective_custom_primaries() else {
        return Err(whereat::at!(JxlError::UnsupportedOperation(
            UnsupportedOperation::PixelFormat
        )));
    };
    let (r, g, b) = primaries.chromaticity();
    let xy = |(x, y)| [x, y];
    let mastering = zenpixels::hdr::MasteringDisplay::new(
        [xy(r), xy(g), xy(b)],
        xy(primaries.white_point().xy()),
        white.nits() * capacity,
        0.0,
    );
    info.source_color.content_light_level = Some(cll);
    info.source_color.mastering_display = Some(mastering);
    info.source_color.diffuse_white = Some(white);
    let color = hdr.format().color().clone().with_diffuse_white(white);
    let hdr = hdr
        .relabel_color(color)
        .map_err(|e| whereat::at!(JxlError::InvalidInput(e.to_string())))?
        .with_origin(base.origin().clone())
        .with_hdr(zenpixels::HdrMetadata::new(Some(cll), Some(mastering)));
    stop.check()
        .map_err(|e| whereat::at!(JxlError::Cancelled(e)))?;
    Ok((hdr, info))
}

// ── Capabilities ────────────────────────────────────────────────────
