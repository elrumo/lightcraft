use super::colour::{bin_factor, stream_bin_factor};
use super::preview::{fit_box, load_embedded_preview};
use super::probe::preview_reason;
use super::{Arc, CameraColourModel, DcpProfile, DenoiseSpec, Filter, HIGHLIGHT_CLIP, Orientation, Rgb32f, SourceInfo, fit, xy_to_temp_tint};
use crate::media::{CameraCrop, Catalogued, RawDecode};
use lightcraft_raster::SourcePixels;

/// Decode a file into a linear Rec.2020 image no larger than `max_edge`, oriented.
///
/// Runs on a rayon worker: its many short parallel loops then start on the worker's own queue
/// instead of each one waking the pool from outside and waiting for it (which costs more than the
/// loops themselves when the machine is busy).
pub fn load_bytes(bytes: &[u8], max_edge: usize) -> Result<(Rgb32f, SourceInfo), String> {
    load_bytes_decoded(bytes, max_edge, RawDecode::default())
}

/// [`load_bytes`] developing a raw file with an imported camera profile (`dcp`) in place of its own colour model.
pub fn load_bytes_with(bytes: &[u8], max_edge: usize, dcp: Option<&DcpProfile>) -> Result<(Rgb32f, SourceInfo), String> {
    load_bytes_decoded(bytes, max_edge, RawDecode { dcp, ..RawDecode::default() })
}

/// [`load_bytes`] for the file of a photo catalogued as `catalogued` says: a raw its camera crops is developed whole
/// when that is the size it was catalogued at ([`develop_in_catalogued_frame`]).
pub fn load_bytes_for(bytes: &[u8], max_edge: usize, catalogued: Catalogued) -> Result<(Rgb32f, SourceInfo), String> {
    load_bytes_decoded(bytes, max_edge, RawDecode { catalogued, ..RawDecode::default() })
}

/// [`load_bytes`] decoding a raw file as `with` says (its camera profile, its outliers, the frame it was catalogued in).
pub fn load_bytes_decoded(bytes: &[u8], max_edge: usize, with: RawDecode<'_>) -> Result<(Rgb32f, SourceInfo), String> {
    rayon::scope(|_| load_bytes_now(std::borrow::Cow::Borrowed(bytes), max_edge, None, false, with).map(|(img, _, info, _)| (img, info)))
}

/// [`load_bytes`] taking the file's bytes: a raw file's bytes are freed as soon as it is decoded
/// (less memory held while it is developed).
pub fn load_vec(bytes: Vec<u8>, max_edge: usize, with: RawDecode<'_>) -> Result<(Rgb32f, SourceInfo), String> {
    rayon::scope(move |_| load_bytes_now(std::borrow::Cow::Owned(bytes), max_edge, None, false, with).map(|(img, _, info, _)| (img, info)))
}

/// [`load_vec`] of the whole picture, held in half floats ([`lightcraft_raster::Rgb16f`]: 6 bytes a pixel, a full-size
/// source for 8-bit renders). A picture file is decoded straight to half floats, never whole in floats; a raw is
/// developed in floats and narrowed after.
pub fn load_vec_compact(bytes: Vec<u8>, with: RawDecode<'_>) -> Result<(SourcePixels, SourceInfo), String> {
    rayon::scope(move |_| {
        if lightcraft_raw::probe(&bytes).is_some() {
            let (img, _, info, _) = load_bytes_now(std::borrow::Cow::Owned(bytes), usize::MAX, None, false, with)?;
            return Ok((SourcePixels::from(img).compact(), info));
        }
        let (img, info) = load_picture(std::borrow::Cow::Owned(bytes), usize::MAX, true)?;
        Ok((img.compact(), info))
    })
}

/// [`load_vec`] for a thumbnail: a DNG that keeps reduced-resolution copies of its raw image (Lightroom's HDR and
/// panorama merges) develops the smallest that covers `max_edge` instead of the whole image. The flag says whether
/// it did: such a picture is not the full image, and an export never renders from it.
pub fn load_vec_reduced(bytes: Vec<u8>, max_edge: usize, with: RawDecode<'_>) -> Result<(Rgb32f, SourceInfo, bool), String> {
    rayon::scope(move |_| {
        load_bytes_now(std::borrow::Cow::Owned(bytes), max_edge, None, true, with).map(|(img, _, info, reduced)| (img, info, reduced))
    })
}

/// [`load_vec`] that also develops the photo's cached denoised picture (`spec`) from the same decode: the plain
/// picture, the denoised one (`None` when it cannot be read or does not fit this raw: the plain one is then all
/// there is) and the source facts. Both pictures are the same size.
pub fn load_vec_pair(
    bytes: Vec<u8>,
    max_edge: usize,
    spec: &DenoiseSpec,
    with: RawDecode<'_>,
) -> Result<(Rgb32f, Option<Rgb32f>, SourceInfo), String> {
    rayon::scope(move |_| {
        load_bytes_now(std::borrow::Cow::Owned(bytes), max_edge, Some(spec), false, with).map(|(img, twin, info, _)| (img, twin, info))
    })
}

/// What a raw's camera crops by itself, if it does: the frame in the whole area its sensor recorded, which
/// [`develop_in_catalogued_frame`] and the import use. Only a Panasonic's in-camera aspect ratio (RW2 tags `0x002f` to
/// `0x0032`): its embedded JPEG shows the whole area, and every other maker's frame is part of how its decoder works
/// today. `None` for a raw it does not crop, or whose numbers don't make a frame.
pub(super) fn camera_crop_of(
    format: lightcraft_raw::RawFormat,
    active: lightcraft_raw::Rect,
    crop: lightcraft_raw::Rect,
    orientation: Orientation,
    lens: impl FnOnce(lightcraft_raw::Rect) -> Option<lightcraft_develop::EmbeddedLens>,
) -> Option<CameraCrop> {
    if format != lightcraft_raw::RawFormat::Rw2 {
        return None;
    }
    let c = crop.clipped(active.width, active.height);
    if active.width < 2 || active.height < 2 || c.width < 2 || c.height < 2 || (c.width, c.height) == (active.width, active.height) {
        return None;
    }
    let (aw, ah) = (active.width as f64, active.height as f64);
    let stored = [c.x as f64 / aw, c.y as f64 / ah, (c.x + c.width) as f64 / aw, (c.y + c.height) as f64 / ah];
    let size = |w: usize, h: usize| -> Option<(u32, u32)> {
        let (w, h) = (u32::try_from(w).ok()?, u32::try_from(h).ok()?);
        Some(if orientation.swaps_axes() { (h, w) } else { (w, h) })
    };
    let (whole, framed) = (size(active.width, active.height)?, size(c.width, c.height)?);
    let frame = super::preview::default_crop_from(stored, orientation, whole.0, whole.1)?;
    Some(CameraCrop { whole, framed, frame, lens: lens(lightcraft_raw::Rect::new(0, 0, active.width, active.height)) })
}

/// Develop `raw` whole when its photo was catalogued whole: for a raw its camera crops ([`camera_crop_of`]), the size a
/// photo was catalogued with says which frame it was imported in. At the whole area's size the crop is the photo's import
/// crop (so the Crop tool can widen it to the whole sensor); at any other size (every photo imported before, and a photo
/// with no size to go by) the raw is developed in the camera's frame, exactly as it always was.
fn develop_in_catalogued_frame(raw: &mut lightcraft_raw::RawImage, catalogued: Catalogued) {
    let whole = lightcraft_raw::Rect::new(0, 0, raw.active_area.width, raw.active_area.height);
    let Some(c) = camera_crop_of(raw.format, raw.active_area, raw.crop, raw.orientation, |_| None) else { return };
    if catalogued == Some(c.whole) {
        raw.crop = whole;
    }
}

/// The denoised camera RGB of `raw` from its cached product, as the plain development would have it: the default
/// crop, and `factor` × `factor` blocks averaged into one pixel when the plain one was binned. Unbinned twins are
/// already RGB (cell-protected by the product), so highlight reconstruction on them is value-based; binned twins
/// still share the block clip mask with the plain development. `None` when the product is missing, damaged, made
/// from something else or not the size of this raw's active area.
fn denoised_camera_rgb(raw: &lightcraft_raw::RawImage, spec: &DenoiseSpec, factor: usize) -> Option<Rgb32f> {
    use lightcraft_denoise::product::{self, Window};
    let a = raw.active_area;
    let header = product::read_header_at(&spec.product).ok()?;
    if header.key != spec.key || (header.width, header.height) != (a.width, a.height) {
        return None;
    }
    if raw.opcodes.list3.is_empty() {
        let c = raw.develop_crop(a.width, a.height);
        let window = Window { x: c.x, y: c.y, width: c.width, height: c.height };
        product::read_window(&spec.product, &spec.key, Some(window), factor, None).ok()
    } else {
        // (the plain development is not binned either when the file has opcodes of this kind: `factor` is 1)
        let whole = product::read(&spec.product, &spec.key, 1).ok()?;
        Some(raw.finish_demosaiced(whole))
    }
}

/// Whether a mosaic is binned for a source of at most `max_edge` pixels: always for a preview's size; beyond it only for a
/// finite edge (an export that asked for less than the sensor) on a device with an export memory `limit`. Without a
/// limit an export demosaics the whole sensor, as it always did.
pub(super) fn bins_at(max_edge: usize, limit: Option<usize>) -> bool {
    max_edge <= crate::media::SourceLevel::Preview.max_edge() || (max_edge < usize::MAX && limit.is_some())
}

fn load_bytes_now(
    bytes: std::borrow::Cow<'_, [u8]>,
    max_edge: usize,
    denoise: Option<&DenoiseSpec>,
    allow_reduced: bool,
    with: RawDecode<'_>,
) -> Result<(Rgb32f, Option<Rgb32f>, SourceInfo, bool), String> {
    let dcp = with.dcp;
    if lightcraft_raw::probe(&bytes).is_some() {
        // a thumbnail (`allow_reduced`, never an export) of a DNG that keeps smaller copies of its raw image
        // (Lightroom's merges) develops the smallest that covers it; a denoised photo's twin needs the full mosaic
        let reduced = (allow_reduced && denoise.is_none() && max_edge < usize::MAX)
            .then(|| lightcraft_raw::decode_reduced(&bytes, max_edge).ok().flatten())
            .flatten();
        let used_reduced = reduced.is_some();
        // A big linear raw (ProRAW) is binned as its tiles are decoded, when the preview needs much less than its size:
        // the full-size samples (293 MB at 48 MP) are never held. Any failure here falls back to the whole decode below,
        // which reports it. (Not with a denoised picture to develop alongside: that one is made at the sensor's size.)
        let streamed = lightcraft_raw::probe_info(&bytes)
            .ok()
            .filter(|_| denoise.is_none() && !used_reduced)
            .and_then(|i| stream_bin_factor(&i, max_edge))
            .and_then(|k| lightcraft_raw::decode_binned(&bytes, k, HIGHLIGHT_CLIP).ok().flatten());
        let pre_binned = streamed.is_some();
        let decoded = match reduced.or(streamed) {
            Some(r) => Ok(r),
            None => lightcraft_raw::decode(&bytes),
        };
        let mut raw = match decoded.map_err(|e| preview_reason(&bytes, e)) {
            Ok(r) => r,
            Err(Ok(why)) => {
                // show the camera's embedded JPEG (rendered, not raw) until the variant is supported
                return load_embedded_preview(&bytes, max_edge)
                    .map(|(img, info)| (img, None, info, false))
                    .ok_or(format!("unsupported raw ({why}) without an embedded preview"));
            }
            Err(Err(e)) => return Err(e),
        };
        // (a raw its camera crops, of a photo catalogued whole: developed whole, the crop being the photo's own)
        develop_in_catalogued_frame(&mut raw, with.catalogued);
        // single outlier photosites, replaced in the mosaic before anything is developed from it (#1345)
        if with.outliers {
            let t = web_time::Instant::now();
            let n = raw.suppress_hot_pixels_with(super::hot_pixel_limit());
            if lightcraft_pipeline::profiling() {
                eprintln!("[profile] raw outliers: {n} photosites replaced in {:.1} ms", t.elapsed().as_secs_f64() * 1e3);
            }
        }
        // Embedded lens corrections are applied by the pipeline ("Enable Profile Corrections"), not baked in
        // (removed before the camera look's binned sensor proxy too, which needs an empty `OpcodeList3`).
        let info = raw.info();
        let lens = crate::lens_profiles::for_raw(&info, || lightcraft_meta::extract(&bytes));
        // the camera look is fitted with the profile the render applies: one chosen by hand over one looked up here, as a
        // looked-up one would be (the share its camera JPEG shows); a file's own correction is what that JPEG shows, so
        // it stays (issue #1049)
        let fitted = match (lens, with.lens) {
            (Some(own), _) if own.source == lightcraft_develop::LensSource::File => Some(own),
            (_, Some(chosen)) => Some(*chosen),
            (lens, None) => lens,
        };
        // (the camera look still pairs the sensor with the camera JPEG through the warp the camera applied to it)
        let lens_geometry = crate::camera_preview::lens_geometry(&raw.opcodes.list3);
        // A DNG's preview already has its lens opcodes applied. Keep them for its single tone fit,
        // then remove them again: the rendered source leaves those corrections to the pipeline.
        let dng_lens_ops = (raw.format == lightcraft_raw::RawFormat::Dng && raw.opcodes.list3.iter().any(|op| op.is_lens_correction()))
            .then(|| raw.opcodes.list3.clone());
        raw.opcodes.list3.retain(|op| !op.is_lens_correction());
        // A camera profile without a tone curve of its own (most chart-made ones: a matrix, maybe a hue/saturation map)
        // keeps the contrast the photo has without it: the file's own DNG tone curve, else the tone of the look fitted
        // to its camera JPEG. (A chart pins colour, not a rendering: its curve would be a choice, and this one is the
        // camera's.)
        let kept_tone = match dcp {
            Some(p) if p.color.profile.tone_curve.is_none() => raw.color.profile.tone_curve.as_ref().and_then(dng_tone_curve).or_else(|| {
                let own = raw.color.clone();
                // the same proxy as the starting colour's fit below: the DNG's lens opcodes back in, no embedded lens
                // (fitted with the file's baseline exposure on, as this profile's render keeps it: `applied_to` adds it)
                let tone = with_dng_lens_ops(&mut raw, dng_lens_ops.as_ref(), fitted.as_ref(), list3, |raw, embedded| {
                    crate::camera_preview::starting_colour_at_file_gain(raw, &bytes, lens_geometry.as_ref(), embedded)
                })
                .2
                .map(|look| look.tone);
                raw.color = own;
                tone
            }),
            _ => None,
        };
        // An imported camera profile replaces the file's colour model (its matrices and look; the shot's white stays), so
        // the starting colour and the white balance scale below come from it, not from a fitted or built-in look.
        // (the white balance stays on the scale the file and its camera give, the one the catalog's
        // `Photo::relative_wb` and the quick previews use: a profile's matrices must not turn a relative white balance
        // into Kelvin, which would read existing edits as absolute temperatures)
        let own_scale = dcp.map(|_| WbScaleOf::new(raw.format, &raw.color, raw.wb_multipliers, &raw.metadata));
        if let Some(p) = dcp {
            raw.color = p.applied_to(&raw.color);
        }
        // Which scale white balance is edited on, and the as-shot white on it, from the file's own colour tags or
        // the camera's measured matrices (`Photo::relative_wb` decides the same from the catalog's camera)
        let scale = WbScaleOf::new(raw.format, &raw.color, raw.wb_multipliers, &raw.metadata);
        let scale = match &own_scale {
            Some(own) => scale.keeping_classification_of(own),
            None => scale,
        };
        // the source's segmentation mattes (DNG semantic masks), read while the starting colour is fitted
        // (a raw without lens data of its own gets the vignetting its camera corrected in its JPEG)
        let dng_lens_kept = dng_lens_ops.is_some();
        // (the fits kept for the file are told apart by the camera profile that replaced its colour model)
        let colour = dcp.map_or(0, |p| crate::camera_preview::colour_key(&p.color));
        let ((xy, t, camera_look, camera_match, fitted_lens), mattes) = rayon::join(
            || {
                with_dng_lens_ops(&mut raw, dng_lens_ops.as_ref(), fitted.as_ref(), list3, |raw, embedded| {
                    crate::camera_preview::decode_fits(raw, &bytes, lens_geometry.as_ref(), embedded.copied(), colour)
                })
            },
            || dng_mattes(&bytes, &info),
        );
        // (a DNG's own lens data stays as the file has it: the fit above only saw it as already applied)
        let lens = if dng_lens_kept { lens } else { fitted_lens };
        let previewless_tone = crate::camera_preview::previewless_tone(&raw, &bytes, scale.own_matrix, &t, &camera_look);
        drop(bytes);
        // Previews and thumbnails bin the mosaic straight to (about) the size they need; only
        // larger levels (exports, 1:1) demosaic the whole sensor.
        let t0 = web_time::Instant::now();
        // (mosaics bin only for previews: a bigger size is an export, which demosaics the whole sensor, except on a device
        // with a memory limit, where `export_job` asks for a smaller edge only when the whole sensor would not fit)
        let bin = bin_factor(&raw, max_edge).filter(|_| !pre_binned && bins_at(max_edge, crate::memory::export_limit()));
        // (binned: block means, and which colours had a clipped sample in each block)
        let binned = match bin {
            Some(k) => raw.develop_binned_masked(k, HIGHLIGHT_CLIP).map_err(|e| e.to_string())?,
            None => None,
        };
        let factor = if binned.is_some() { bin.unwrap_or(1) } else { 1 };
        let use_twin_mask = binned.is_some();
        let (img, clip_mask) = match binned {
            Some((img, mask)) => (img, Some(mask)),
            None => {
                let method = if max_edge <= 600 { lightcraft_raw::Method::Bilinear } else { lightcraft_raw::Method::Ahd };
                // demosaiced white balanced (the as-shot white the colour model below applies), camera RGB after it
                // (demosaiced on the sensor's own scale, neutral edges get coloured outlines), and which channels
                // were interpolated from clipped samples (issue #1328)
                raw.take_develop_balanced_masked(method, t.wb, HIGHLIGHT_CLIP).map_err(|e| e.to_string())?
            }
        };
        // the same development from the denoised mosaic, when the photo has been denoised
        let twin = denoise.and_then(|spec| denoised_camera_rgb(&raw, spec, factor)).filter(|d| d.width == img.width && d.height == img.height);
        // the samples aren't needed any more (the colour model below reads only the tags)
        raw.data = lightcraft_raw::RawData::U16(Vec::new());
        let hue_sat = camera_look.as_ref().and_then(|p| p.hue_sat.as_ref()).and_then(crate::camera_preview::HueSat::new);
        // A DNG's own profile look (hue/saturation map, look table), DNG spec chapter 6.
        let tables = lightcraft_raw::profile::ProfileTables::new(&raw.color.profile, lightcraft_raw::color::illuminant_weight(&raw.color, xy));
        let colour = CameraColourModel {
            wb: t.wb,
            matrix: camera_look.as_ref().map(|p| p.matrix.mul(&t.matrix)).unwrap_or(t.matrix),
            gain: 2f32.powf(t.baseline_exposure as f32),
            tables: tables.as_ref(),
            hue_sat: hue_sat.as_ref(),
        };
        // camera RGB → what the pipeline takes: clipped highlights rebuilt, white balance and the colour model applied,
        // fitted to `max_edge` and upright (the same for the plain and the denoised picture)
        // Unbinned denoised twins are already RGB (the product's cell-protected representation). The
        // ordinary demosaic's sensor mask does not describe them; applying it would put Bayer-pattern
        // colour into a uniform protected cell. Binned twins keep the existing block mask.
        let finish = |mut img: Rgb32f, use_mask: bool| {
            let mut stages = vec![("develop", t0.elapsed())];
            stages.push(("transform", t0.elapsed()));
            match (use_mask, &clip_mask) {
                (true, Some(mask)) => colour.rebuild_highlights_masked(&mut img, mask),
                _ => colour.rebuild_highlights(&mut img),
            }
            stages.push(("highlights", t0.elapsed()));
            colour.apply(&mut img);
            stages.push(("colour", t0.elapsed()));
            // a full-size render keeps the picture (fitting it to its own size would copy it, ~390 MB at 33 MP)
            let img = if img.width.max(img.height) > max_edge { fit(&img, max_edge, max_edge, Filter::Box) } else { img };
            stages.push(("fit", t0.elapsed()));
            let img = img.into_oriented(raw.orientation);
            stages.push(("orient", t0.elapsed()));
            (img, stages)
        };
        let (img, stages) = finish(img, true);
        if lightcraft_pipeline::profiling() {
            let mut prev = std::time::Duration::ZERO;
            let parts: Vec<String> = stages
                .iter()
                .map(|(n, t)| {
                    let d = *t - prev;
                    prev = *t;
                    format!("{n} {:.1}", d.as_secs_f64() * 1e3)
                })
                .collect();
            eprintln!("[profile] raw source {}×{} (max {max_edge}, ms after decode): {}", img.width, img.height, parts.join(", "));
        }
        let twin = twin.map(|picture| finish(picture, use_twin_mask).0);
        // White balance re-evaluates the file's own colour model (when it has one and no file-local look matrix sits
        // on top of it). A model's measured matrices never do: they only give the Kelvin scale its numbers, and the
        // picture is adapted from the as-shot white as every fitted look is (so settings from before that scale
        // existed render exactly as they did, `lightcraft_pipeline::local::legacy_white`).
        let camera_color = (scale.own_matrix && !t.matrix_is_fallback && (camera_look.is_none() || raw.format == lightcraft_raw::RawFormat::Dng))
            .then(|| {
                let tags = lightcraft_raw::ColorData { profile: Default::default(), ..raw.color.clone() };
                Arc::new(lightcraft_pipeline::CameraColor { tags, developed_for: xy })
            });
        let profile_curve = raw.color.profile.tone_curve.as_ref().and_then(dng_tone_curve);
        // an imported profile's own curve is applied per channel, as Adobe applies it (issue #5147)
        let camera_tone_rgb = dcp.is_some() && profile_curve.is_some();
        let camera_tone = camera_tone_of(dcp.is_some(), camera_look.as_ref().map(|p| p.tone).or(previewless_tone), profile_curve, kept_tone);
        // Apple ProRAW's own profile curve renders in Lightroom's chain from process V18, whose
        // Contrast adapts to the image as decoded (at its own exposure, before any edit)
        let proraw =
            (dcp.is_none() && camera_look.is_none()).then(|| proraw_tone(&raw, t.baseline_exposure as f32, &img.data)).flatten().map(Arc::new);
        let local_tone = local_tone(&raw);
        // From process V19 a profile without a tone curve of its own (Adobe Standard) renders with the fitted
        // default curve, shifted by the camera's measured exposure offset (`lightcraft_pipeline::default_tone`).
        let default_tone = dcp.filter(|p| p.color.profile.tone_curve.is_none()).map(|_| {
            let m = &raw.metadata;
            lightcraft_pipeline::default_tone::camera_ev(m.make.as_deref().unwrap_or(""), m.model.as_deref().unwrap_or(""))
        });
        let (temp, tint) = scale.as_shot(balanced_white(&raw.color, xy));
        return Ok((
            img,
            twin,
            SourceInfo {
                raw: true,
                as_shot_temp: temp,
                as_shot_tint: tint,
                lens,
                relative_wb: scale.relative,
                legacy_relative_wb: scale.legacy_relative,
                camera_color,
                camera_tone,
                camera_match: camera_match.map(Arc::new),
                camera_tone_rgb,
                default_tone,
                mattes,
                local_tone,
                hdr_gain: None,
                proraw,
                // (the catalog knows the original's size and the photo's id: `media::source_info`)
                native_long: None,
                native_size: None,
                film_salt: 0,
                clip_time: None,
                // (the render job's snapshot: `MediaCache::with_profiles`)
                profiles: Default::default(),
            },
            used_reduced,
        ));
    }
    let (img, info) = load_picture(bytes, max_edge, false)?;
    Ok((img.into_f32(), None, info, false))
}

/// A picture file (not a raw) decoded into the working space, no larger than `max_edge`, oriented; in half floats
/// straight from the file's samples where the decode can make them (`half`, [`lightcraft_codecs::DecodeOptions::half`]).
fn load_picture(bytes: std::borrow::Cow<'_, [u8]>, max_edge: usize, half: bool) -> Result<(SourcePixels, SourceInfo), String> {
    let mut d = lightcraft_codecs::decode(&bytes, lightcraft_codecs::DecodeOptions { half, ..fit_box(max_edge) }).map_err(|e| e.to_string())?;
    // a Portrait photo's depth map (HEIC, JPEG), oriented like the picture
    let orientation = Orientation::from_exif(d.orientation);
    let stored = (d.source_width as usize, d.source_height as usize);
    let depth = lightcraft_codecs::depth::depth(&bytes)
        .and_then(|z| map_orientation((z.width, z.height), stored, orientation).map(|turn| depth_mattes(z.width, z.height, z.data, turn)));
    // an HDR photo's gain map (an iPhone HEIC, an Ultra HDR JPEG), turned like the picture
    let hdr_gain = lightcraft_codecs::gainmap::read(&bytes).map(|g| Arc::new(orient_gain(g, orientation)));
    drop(bytes);
    let info = SourceInfo { mattes: depth, hdr_gain, ..SourceInfo::default() };
    // (made only for a picture that fits the box)
    if let Some(h) = d.half.take() {
        return Ok((h.into_oriented(orientation).into(), info));
    }
    let img = d.into_working();
    let img = if img.width.max(img.height) > max_edge { fit(&img, max_edge, max_edge, Filter::Mitchell) } else { img };
    Ok((img.into_oriented(orientation).into(), info))
}

/// A gain map turned by `o`, as the picture it belongs to is (a JPEG's EXIF orientation; a HEIC's is applied already).
fn orient_gain(mut g: lightcraft_codecs::gainmap::JpegGainMap, o: Orientation) -> lightcraft_codecs::gainmap::JpegGainMap {
    if o == Orientation::Normal {
        return g;
    }
    let ch = g.gain.channels;
    let px = |c: &[u8]| if ch == 3 { [f32::from(c[0]), f32::from(c[1]), f32::from(c[2])] } else { [f32::from(c[0]); 3] };
    let codes = Rgb32f { width: g.gain.width, height: g.gain.height, data: g.gain.data.chunks_exact(ch).map(px).collect() };
    let turned = codes.into_oriented(o);
    g.gain.width = turned.width;
    g.gain.height = turned.height;
    g.gain.data = turned.data.iter().flat_map(|p| p.iter().take(ch).map(|v| *v as u8)).collect();
    g
}

/// How a depth map of `map` pixels is turned to lie over its picture, stored `picture` pixels and turned by `o`: like
/// the picture, or not at all when the map is stored upright already (a camera whose sensor stands upright). `None` when
/// it lies across the picture either way: which way to turn it isn't known, and a depth on its side is worse than an
/// estimate.
fn map_orientation(map: (usize, usize), picture: (usize, usize), o: Orientation) -> Option<Orientation> {
    let turned = |(w, h): (usize, usize), o: Orientation| if o.swaps_axes() { (h, w) } else { (w, h) };
    // (a square, or nearly one, neither lies nor stands)
    let wide = |(w, h): (usize, usize)| w as f64 > h as f64 * 1.05;
    let tall = |(w, h): (usize, usize)| wide((h, w));
    let shown = turned(picture, o);
    [o, Orientation::Normal].into_iter().find(|t| {
        let m = turned(map, *t);
        !(wide(m) && tall(shown) || tall(m) && wide(shown))
    })
}

/// Mattes holding only a file's depth map: `w × h` disparity as stored, normalized to nearness and
/// turned by `orientation` ([`map_orientation`]).
fn depth_mattes(w: usize, h: usize, disparity: Vec<f32>, orientation: Orientation) -> Arc<lightcraft_pipeline::masks::Mattes> {
    let mut m = lightcraft_pipeline::masks::Mattes::default();
    m.set_depth(normalized_depth(w, h, disparity).into_oriented(orientation));
    Arc::new(m)
}

/// `w × h` disparity as nearness 0..1 ([`lightcraft_pipeline::lensblur::normalize`]).
fn normalized_depth(w: usize, h: usize, disparity: Vec<f32>) -> lightcraft_raster::Plane {
    let mut p = lightcraft_raster::Plane { width: w, height: h, data: disparity };
    lightcraft_pipeline::lensblur::normalize(&mut p);
    p
}

/// Which white-balance scale a raw is edited on, decided from the file alone, the way the catalog decides it from
/// the photo's format and camera (`lightcraft_catalog::relative_wb_camera`; a test keeps the two in step).
///
/// A file with colour matrices of its own (DNG) has an absolute scale from its tags. A file without
/// (`camera_preview::file_local_look`) has one when its camera's matrices are measured
/// (`lightcraft_raw::spectral`), else when its camera's white-balance presets give one
/// (`lightcraft_raw::kelvin_presets`): either turns its as-shot multipliers into Kelvin and tint, nothing else — the
/// look stays the file's fit. Any other raw is edited relative to its as-shot look (6500 K / 0 means as shot).
pub(crate) struct WbScaleOf {
    pub(super) own_matrix: bool,
    pub(super) relative: bool,
    /// Kelvin through the camera's measured matrices or presets: edited on the relative scale before those were used.
    pub(super) legacy_relative: bool,
    /// The as-shot white through the measured matrices or the presets, when that is where the scale comes from.
    pub(super) scale_white: Option<lightcraft_color::Xy>,
    /// The camera's measured matrices, when they give the scale.
    camera: Option<&'static lightcraft_raw::spectral::Camera>,
}

/// The white balance a DNG of a raw's camera RGB (Photo Merge) declares so that it shows as its source does
/// ([`WbScaleOf::dng_white`]).
pub(crate) enum DngWhite {
    /// Colour tags with the camera's measured matrices: the DNG reads every white through them, as the source does.
    Matrices(Box<lightcraft_raw::ColorData>),
    /// The white the source's scale shows at As Shot.
    At(lightcraft_color::Xy),
}

impl WbScaleOf {
    pub(crate) fn new(
        format: lightcraft_raw::RawFormat,
        color: &lightcraft_raw::ColorData,
        wb_multipliers: Option<[f32; 3]>,
        meta: &lightcraft_meta::Metadata,
    ) -> Self {
        // (samples stored white-balanced, a Canon sRAW's: the multipliers are 1, the white is the one the file records)
        let wb_multipliers = color.recorded_wb.or(wb_multipliers);
        let own_matrix = lightcraft_raw::color::has_matrix(color);
        let fitted = crate::camera_preview::file_local_look(format) && !own_matrix;
        let model = meta.model.as_deref().filter(|_| fitted);
        let camera = model.and_then(|model| lightcraft_raw::spectral::find(meta.make.as_deref(), model));
        let presets = camera.is_none() && model.is_some_and(|model| lightcraft_raw::kelvin_presets::covers(meta.make.as_deref(), model));
        // samples already balanced (Sony M / S ARWs) carry unit multipliers; As Shot is the white they were balanced to
        // (issue #4078: the unit multipliers read through the camera's matrices as a very warm, green white).
        // Preparatory: the RAW converter still sets `balanced_with` to `None`, so decoded files don't take this path yet
        let as_shot = usable_balance(color).or(wb_multipliers);
        let scale_white = match camera {
            Some(c) => lightcraft_raw::spectral::as_shot_white_through(c, color, as_shot),
            None if presets => lightcraft_raw::kelvin_presets::as_shot_white(color, as_shot),
            None => None,
        };
        let covered = camera.is_some() || presets;
        WbScaleOf { own_matrix, relative: fitted && !covered, legacy_relative: fitted && covered, scale_white, camera }
    }

    /// This scale (a raw's, with an imported camera profile's colour model) on the white-balance scale `own` (the
    /// same raw's with its own colour) gives: relative, or Kelvin edited on the relative scale before. The matrices,
    /// and so the colour and the as-shot reading, stay this scale's.
    pub(super) fn keeping_classification_of(self, own: &WbScaleOf) -> Self {
        WbScaleOf { relative: own.relative, legacy_relative: own.legacy_relative, ..self }
    }

    /// What a DNG of this raw's camera RGB declares so that it shows the white balance as this scale does: the
    /// camera's measured matrices when they give the scale, else the white the scale shows at As Shot (the presets'
    /// reading; 6500 K / 0 on the relative scale; else `own`, the white the file's tags give).
    pub(crate) fn dng_white(&self, color: &lightcraft_raw::ColorData, own: lightcraft_color::Xy) -> DngWhite {
        if let Some(camera) = self.camera {
            let mut c = lightcraft_raw::ColorData { profile: Default::default(), kelvin_presets: None, ..color.clone() };
            if camera.fill(&mut c) {
                return DngWhite::Matrices(Box::new(c));
            }
        }
        if self.relative {
            return DngWhite::At(lightcraft_color::cct::temp_tint_to_xy(6500.0, 0.0));
        }
        DngWhite::At(self.scale_white.unwrap_or(own))
    }
    /// The as-shot temperature and tint on the file's scale: the relative scale's reference, the white through
    /// the measured matrices or the presets, else `own` (the white the file's own tags give). Whole numbers, as the
    /// catalog keeps them. A covered camera whose file names no white (no multipliers, or no presets) falls back to
    /// `own`, D65.
    pub(super) fn as_shot(&self, own: lightcraft_color::Xy) -> (f64, f64) {
        if self.relative {
            return (6500.0, 0.0);
        }
        let (t, tint) = xy_to_temp_tint(self.scale_white.unwrap_or(own));
        (t.round(), tint.round())
    }
}

/// The as-shot white `xy` (read from the file's tags or its multipliers) unless the samples were balanced before
/// they reached us ([`lightcraft_raw::ColorData::balanced_with`], Sony M / S ARWs): then the white they were balanced
/// to, through `color`'s matrices, explicit as-shot tags first. [`WbScaleOf`] does this through the camera's measured
/// matrices; this covers an imported camera profile's, where the scale has no white of its own (issue #4078).
/// It sets As Shot only: under a camera profile the picture is still developed for `xy`
/// ([`lightcraft_pipeline::CameraColor::developed_for`]), so the converter must not set `balanced_with` before
/// that follows.
pub(super) fn balanced_white(color: &lightcraft_raw::ColorData, xy: lightcraft_color::Xy) -> lightcraft_color::Xy {
    match usable_balance(color) {
        Some(m) => lightcraft_raw::color::as_shot_white_of(color, Some(m)),
        None => xy,
    }
}

/// The multipliers a pre-balanced raw's samples were balanced with, when every gain is positive and finite.
fn usable_balance(color: &lightcraft_raw::ColorData) -> Option<[f32; 3]> {
    color.balanced_with.filter(|m| m.iter().all(|v| *v > 0.0 && v.is_finite()))
}

/// The raw's gain table map with where its developed picture (the default crop, oriented) sits in
/// the active area: rendered when the photo's "Camera local tone mapping" option is on.
fn local_tone(raw: &lightcraft_raw::RawImage) -> Option<Arc<lightcraft_pipeline::local_tone::LocalTone>> {
    let map = raw.color.profile.gain_table_map.clone()?;
    let a = raw.active_area;
    let (aw, ah) = (a.width.max(1) as f64, a.height.max(1) as f64);
    let c = raw.develop_crop(a.width, a.height);
    let rect = [c.x as f64 / aw, c.y as f64 / ah, c.width as f64 / aw, c.height as f64 / ah];
    let placement = lightcraft_raw::gaintable::SourcePlacement { rect, orientation: raw.orientation };
    Some(Arc::new(lightcraft_pipeline::local_tone::LocalTone { map, placement }))
}

/// The semantic masks of a DNG that AI masks understand, and its depth map, over the developed
/// image (default crop, oriented like it). Person mattes without a confidently selected pixel are left out (the
/// Subject mask then falls back to its heuristic); a sky matte counts even when empty (no sky).
fn dng_mattes(bytes: &[u8], raw: &lightcraft_raw::RawInfo) -> Option<Arc<lightcraft_pipeline::masks::Mattes>> {
    use lightcraft_pipeline::masks::{MatteKind, Mattes};
    use lightcraft_raw::semantic::SemanticMaskExt;
    if raw.format != lightcraft_raw::RawFormat::Dng {
        return None;
    }
    let mut mattes = Mattes::default();
    for m in lightcraft_raw::semantic_masks(bytes) {
        let Some(kind) = matte_kind(&m.name) else { continue };
        let Some(img) = m.developed(raw.active_area, raw.crop) else { continue };
        if kind != MatteKind::Sky && !img.data.iter().any(|&v| v >= 128) {
            continue;
        }
        mattes.push(kind, img.into_oriented(raw.orientation));
    }
    // a DNG 1.5 depth map, taken to span the developed picture
    if let Some(d) = lightcraft_raw::depth::depth_map(bytes) {
        mattes.set_depth(normalized_depth(d.width, d.height, d.disparity).into_oriented(raw.orientation));
    }
    (!mattes.is_empty()).then(|| Arc::new(mattes))
}

/// What a semantic mask selects, by its `SemanticName`: Apple's (iPhone ProRAW) are named after
/// their auxiliary image types, `urn:com:apple:photo:<year>:aux:<type>`. Other names: `None`.
fn matte_kind(name: &str) -> Option<lightcraft_pipeline::masks::MatteKind> {
    use lightcraft_pipeline::masks::MatteKind::*;
    let kind = name.strip_prefix("urn:com:apple:photo:")?.rsplit(':').next()?;
    Some(match kind {
        "semanticskymatte" => Sky,
        "semanticskinmatte" => Skin,
        "semantichairmatte" => Hair,
        "semanticteethmatte" => Teeth,
        "semanticglassesmatte" => Glasses,
        "portraiteffectsmatte" => Person,
        _ => return None,
    })
}

/// A DNG `ProfileToneCurve` (linear in, linear out, 1.0 = white after exposure compensation) as the
/// finish stage's camera tone curve: 32 knots, log-spaced over 12 stops below white; above white
/// the camera tone's shoulder continues it. The DNG applies the curve to each RGB channel; the finish
/// stage applies it to luminance, so the curve carries the chroma scales a per-channel curve gives
/// ([`lightcraft_pipeline::tone::channel_chroma`]): without them an iPhone ProRAW rendered with 74% of the
/// colourfulness of Apple's own render, and of Lightroom's.
pub(crate) fn dng_tone_curve(curve: &lightcraft_raw::profile::ToneCurve) -> Option<lightcraft_pipeline::tone::CameraTone> {
    use lightcraft_raw::profile::ToneCurveEval;
    let knots: [[f32; 2]; 32] = std::array::from_fn(|i| {
        let x = 2f32.powf(-12.0 + 12.0 * i as f32 / 31.0);
        [x, curve.eval(x).min(0.9995)]
    });
    Some(lightcraft_pipeline::tone::CameraTone::new(knots)?.with_channel_chroma())
}

/// Apple ProRAW: a DNG whose EXIF `Make` is Apple and that carries a `ProfileToneCurve`, the one
/// camera Lightroom's tone operators were measured on (`lightcraft_pipeline::proraw`).
pub(crate) fn is_apple_proraw(raw: &lightcraft_raw::RawImage) -> bool {
    raw.format == lightcraft_raw::RawFormat::Dng
        && raw.color.profile.tone_curve.is_some()
        && raw.metadata.make.as_deref().is_some_and(|m| m.trim().eq_ignore_ascii_case("apple"))
}

/// Apple ProRAW's `ProfileToneCurve` for Lightroom's tone chain: [`PRORAW_TONE_KNOTS`] knots
/// (within 0.03 L* of its 257-point curve), log-spaced over 12 stops below white, with the file's
/// BaselineExposure `baseline_ev` and the Contrast key of its decoded `pixels` (scene-linear, with
/// that exposure in them). `None` for any other raw.
///
/// [`PRORAW_TONE_KNOTS`]: lightcraft_pipeline::proraw::PRORAW_TONE_KNOTS
pub(crate) fn proraw_tone(raw: &lightcraft_raw::RawImage, baseline_ev: f32, pixels: &[[f32; 3]]) -> Option<lightcraft_pipeline::proraw::ProRawTone> {
    use lightcraft_pipeline::proraw::{PRORAW_TONE_KNOTS, ProRawTone, lr_key};
    use lightcraft_raw::profile::ToneCurveEval;
    let curve = raw.color.profile.tone_curve.as_ref().filter(|_| is_apple_proraw(raw))?;
    let last = (PRORAW_TONE_KNOTS - 1) as f32;
    let knots = (0..PRORAW_TONE_KNOTS)
        .map(|i| {
            let x = 2f32.powf(-12.0 + 12.0 * i as f32 / last);
            [x, curve.eval(x).min(0.9995)]
        })
        .collect();
    let tone = ProRawTone::new(knots, baseline_ev, None)?;
    let key = lr_key(pixels, tone.baseline_exposure());
    Some(tone.with_key(key))
}

/// A raw's `OpcodeList3`.
fn list3(raw: &mut lightcraft_raw::RawImage) -> &mut Vec<lightcraft_raw::Opcode> {
    &mut raw.opcodes.list3
}

/// `fit(raw, embedded)` with a DNG's lens opcodes `ops` back in `raw`'s `OpcodeList3` (`list3`), as its preview has
/// them applied, and the list as it was afterwards. With the opcodes restored the proxy already includes the
/// vignetting, so `embedded` is `None` then (else `lens`): every tone fit of one photo sees the same proxy.
fn with_dng_lens_ops<R, L, T>(
    raw: &mut R,
    ops: Option<&Vec<lightcraft_raw::Opcode>>,
    lens: Option<&L>,
    list3: fn(&mut R) -> &mut Vec<lightcraft_raw::Opcode>,
    fit: impl FnOnce(&mut R, Option<&L>) -> T,
) -> T {
    let removed = ops.map(|ops| std::mem::replace(list3(raw), ops.clone()));
    let embedded = if removed.is_some() { None } else { lens };
    let out = fit(raw, embedded);
    if let Some(ops) = removed {
        *list3(raw) = ops;
    }
    out
}

/// The tone a raw's starting look gets from its camera: `look` (the tone of the look fitted to the camera JPEG),
/// `curve` (the colour model's own tone curve: the file's, or with an imported camera profile, the profile's) and
/// `kept` (the photo's own tone, kept for a profile without a curve). With a camera profile (`profile`), its curve
/// comes first, then the kept tone, and the fitted look's only last: the look was fitted without the profile, so it
/// must not replace the profile's curve or the contrast kept for it. Without one, the fitted look leads as before.
fn camera_tone_of<T>(profile: bool, look: Option<T>, curve: Option<T>, kept: Option<T>) -> Option<T> {
    if profile { curve.or(kept).or(look) } else { look.or(curve).or(kept) }
}

#[cfg(test)]
mod camera_tone_tests {
    use super::camera_tone_of;

    /// CodeRabbit on #1063: with an imported camera profile, a fitted camera look's tone replaced the profile's own
    /// tone curve and the tone kept for a profile without one. Without a profile the order is unchanged.
    #[test]
    fn a_camera_profiles_curve_and_kept_tone_come_before_the_fitted_look() {
        assert_eq!(camera_tone_of(true, Some("look"), Some("profile"), Some("kept")), Some("profile"));
        assert_eq!(camera_tone_of(true, Some("look"), None, Some("kept")), Some("kept"));
        assert_eq!(camera_tone_of(true, Some("look"), None, None), Some("look"));
        assert_eq!(camera_tone_of(false, Some("look"), Some("file"), Some("kept")), Some("look"));
        assert_eq!(camera_tone_of(false, None, Some("file"), Some("kept")), Some("file"));
        assert_eq!(camera_tone_of::<&str>(false, None, None, None), None);
    }
}

#[cfg(test)]
mod wb_scale_tests {
    use super::WbScaleOf;

    /// CodeRabbit on #1063: a raw edited on the relative white-balance scale (no colour matrices, none measured for
    /// its camera) turned to Kelvin once an imported camera profile's matrices replaced its colour, so its existing
    /// edits (6500 K / 0 = as shot) were read as absolute temperatures, and the catalog and quick previews still
    /// used the relative scale. The profile's matrices stay; the scale is the file's.
    #[test]
    fn a_camera_profile_keeps_a_relative_white_balance_relative() {
        let format = lightcraft_raw::RawFormat::Cr3;
        let meta = lightcraft_meta::Metadata::default();
        let own_color = lightcraft_raw::ColorData::default();
        let own = WbScaleOf::new(format, &own_color, Some([2.0, 1.0, 1.5]), &meta);
        assert!(own.relative && !own.own_matrix, "a matrix-less raw of an unmeasured camera is relative");
        let m = lightcraft_color::Mat3([[0.9, 0.1, 0.0], [0.1, 0.8, 0.1], [0.0, 0.2, 0.8]]);
        let profiled = lightcraft_raw::ColorData { illuminant: [21, 0], color_matrix: [Some(m), None], ..Default::default() };
        let with = WbScaleOf::new(format, &profiled, Some([2.0, 1.0, 1.5]), &meta);
        assert!(!with.relative, "the profile's matrices alone would make it Kelvin");
        let kept = with.keeping_classification_of(&own);
        assert!(kept.relative && !kept.legacy_relative && kept.own_matrix, "relative, with the profile's matrices");
        assert_eq!(kept.as_shot(lightcraft_color::Xy { x: 0.3127, y: 0.329 }), (6500.0, 0.0));
    }
}

#[cfg(test)]
mod lens_ops_tests {
    use lightcraft_raw::Opcode;

    use super::with_dng_lens_ops;

    fn same(v: &mut Vec<Opcode>) -> &mut Vec<Opcode> {
        v
    }

    /// Both tone fits of a DNG (the kept tone for a camera profile without a curve, and the starting colour) see its
    /// lens opcodes restored and no embedded lens; the list is as it was afterwards (CodeRabbit on #1063: the
    /// kept-tone fit ran without the opcodes and with the embedded lens).
    #[test]
    fn a_dngs_tone_fit_sees_its_lens_opcodes_and_no_embedded_lens() {
        let vignette = Opcode::FixVignetteRadial { k: [0.1, 0.0, 0.0, 0.0, 0.0], center: [0.5, 0.5] };
        let ops = vec![vignette.clone()];
        let mut list: Vec<Opcode> = Vec::new();
        let lens = 7;
        let seen = with_dng_lens_ops(&mut list, Some(&ops), Some(&lens), same, |l, embedded| (l.clone(), embedded.copied()));
        assert_eq!(seen, (vec![vignette], None), "the opcodes are in, the embedded lens is not");
        assert!(list.is_empty(), "the list is as it was");
        let seen = with_dng_lens_ops(&mut list, None, Some(&lens), same, |l, embedded| (l.len(), embedded.copied()));
        assert_eq!(seen, (0, Some(7)), "without DNG lens opcodes the embedded lens is used");
    }
}
