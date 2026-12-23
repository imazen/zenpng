//! PNG decode pipeline: chunk parsing, row decoding, color conversion, info assembly.

pub(crate) mod apng;
pub(crate) mod direct;
pub(crate) mod idot;
pub(crate) mod interlace;
pub(crate) mod pipeline;
pub(crate) mod postprocess;
pub(crate) mod row;

use alloc::borrow::Cow;
use alloc::vec::Vec;

use enough::Stop;
use zencodec::Cicp;
use zenpixels::hdr::{ContentLightLevel, MasteringDisplay};

use crate::chunk::ancillary::PngAncillary;
use crate::chunk::ihdr::Ihdr;
use crate::chunk::{ChunkIter, PNG_SIGNATURE};
use crate::decode::{PhysUnit, PngChromaticities, PngDecodeOutput, PngInfo};
use crate::error::PngError;
#[allow(unused_imports)]
use whereat::at;

use self::interlace::decode_interlaced;
use self::postprocess::{OutBuf, RowExpander, build_pixel_buffer, build_pixel_data};
use self::row::RowDecoder;

// ── PngInfo construction ────────────────────────────────────────────

/// Build `PngInfo` from parsed IHDR and ancillary metadata.
pub(crate) fn build_png_info(ihdr: &Ihdr, ancillary: &mut PngAncillary) -> PngInfo {
    let has_alpha = ihdr.has_alpha() || ancillary.trns.is_some();
    let sequence = if let Some((n, _)) = ancillary.actl {
        zencodec::ImageSequence::Animation {
            frame_count: Some(n),
            loop_count: None,
            random_access: false,
        }
    } else {
        zencodec::ImageSequence::Single
    };

    let source_gamma = ancillary.gamma;
    let srgb_intent = ancillary.srgb_intent;

    let chromaticities = ancillary.chrm.map(|c| PngChromaticities {
        white_x: c[0],
        white_y: c[1],
        red_x: c[2],
        red_y: c[3],
        green_x: c[4],
        green_y: c[5],
        blue_x: c[6],
        blue_y: c[7],
    });

    let cicp = ancillary
        .cicp
        .and_then(|bytes| Cicp::try_from_bytes(bytes).ok());

    let content_light_level = ancillary.clli.map(|c| {
        ContentLightLevel::new(
            (c[0] / 10000).min(65535) as u16,
            (c[1] / 10000).min(65535) as u16,
        )
    });

    let mastering_display = ancillary.mdcv.as_ref().and_then(|m| {
        if m.len() < 24 {
            return None;
        }
        // mDCV: 6×u16 BE chromaticities (Rx, Ry, Gx, Gy, Bx, By)
        //     + 2×u16 BE white point (Wx, Wy)
        //     + u32 BE max_luminance + u32 BE min_luminance
        // = 24 bytes. u16 values in units of 0.00002 (same as MasteringDisplay).
        let read_u16 = |off: usize| u16::from_be_bytes(m[off..off + 2].try_into().unwrap());
        let read_u32 = |off: usize| u32::from_be_bytes(m[off..off + 4].try_into().unwrap());

        // mDCV u16 chromaticities are in units of 0.00002; luminance u32 in units of 0.0001 cd/m²
        let xy = |off: usize| read_u16(off) as f32 * 0.00002;
        let lum = |off: usize| read_u32(off) as f32 * 0.0001;
        Some(MasteringDisplay::new(
            [
                [xy(0), xy(2)],  // Red
                [xy(4), xy(6)],  // Green
                [xy(8), xy(10)], // Blue
            ],
            [xy(12), xy(14)], // White point
            lum(16),          // max_luminance
            lum(20),          // min_luminance
        ))
    });

    let (pixels_per_unit_x, pixels_per_unit_y, phys_unit) =
        if let Some((ppux, ppuy, unit)) = ancillary.phys {
            let pu = match unit {
                1 => PhysUnit::Meter,
                _ => PhysUnit::Unknown,
            };
            (Some(ppux), Some(ppuy), Some(pu))
        } else {
            (None, None, None)
        };

    PngInfo {
        width: ihdr.width,
        height: ihdr.height,
        has_alpha,
        sequence,
        bit_depth: ihdr.bit_depth,
        color_type: ihdr.color_type,
        icc_profile: ancillary.icc_profile.clone(),
        exif: ancillary.exif.clone(),
        xmp: ancillary.xmp.clone(),
        source_gamma,
        srgb_intent,
        chromaticities,
        cicp,
        content_light_level,
        content_light_level_raw: ancillary.clli,
        mastering_display,
        mastering_display_raw: ancillary.mdcv.as_deref().and_then(|m| m.try_into().ok()),
        pixels_per_unit_x,
        pixels_per_unit_y,
        phys_unit,
        text_chunks: ancillary.text_chunks.clone(),
        background: ancillary.background,
        last_modified: ancillary.last_modified,
        significant_bits: ancillary.significant_bits,
        interlaced: ihdr.interlace == 1,
        palette_size: ancillary
            .palette
            .as_ref()
            .map(|p| (p.len() / 3).min(u16::MAX as usize) as u16),
        compressed_data_size: ancillary.idat_bytes,
        creating_tool: ancillary.creating_tool.clone(),
        // Moved, not cloned: payload bytes live in exactly one place, so
        // enabling collection adds one payload copy beyond the input, never
        // two live copies at once.
        unknown_chunks: core::mem::take(&mut ancillary.unknown_chunks),
    }
}

// ── Probe helper ────────────────────────────────────────────────────

/// Options controlling bounded metadata probing (Model A: discovery-first).
///
/// Enforces cancellation, metadata policy gates (avoiding decompression of
/// disallowed `iCCP`/`iTXt` chunks), actual probe-time ancillary memory caps,
/// and optional animation frame caps (`probe_full`), without rejecting valid
/// oversized image dimensions.
pub(crate) struct ProbeOptions<'a> {
    pub skip_critical_crc: bool,
    pub stop: Option<&'a dyn Stop>,
    pub allow_icc: bool,
    pub allow_exif: bool,
    pub allow_xmp: bool,
    pub max_memory_bytes: Option<u64>,
    pub max_frames: Option<u32>,
}

impl Default for ProbeOptions<'_> {
    fn default() -> Self {
        Self {
            skip_critical_crc: false,
            stop: None,
            allow_icc: true,
            allow_exif: true,
            allow_xmp: true,
            max_memory_bytes: None,
            max_frames: None,
        }
    }
}

/// Probe PNG metadata without decoding pixels.
pub(crate) fn probe_png(data: &[u8]) -> crate::error::Result<PngInfo> {
    probe_png_with(data, false)
}

/// [`probe_png`] that skips critical-chunk CRC checks when the decode it
/// precedes does (`PngDecodeConfig::skip_critical_chunk_crc`), so probing
/// never rejects a file the decoder accepts. `unknown_chunks` stays empty:
/// probe is a pre-scan, and verbatim payload copies are reserved for the
/// decoder's opt-in (`PngDecodeConfig::collect_unknown_chunks`).
pub(crate) fn probe_png_with(
    data: &[u8],
    skip_critical_crc: bool,
) -> crate::error::Result<PngInfo> {
    probe_png_with_options(
        data,
        &ProbeOptions {
            skip_critical_crc,
            ..ProbeOptions::default()
        },
    )
}

/// Probe PNG metadata with cancellation, metadata policy gates, probe-time
/// ancillary memory limits, and optional frame-count bounds (`probe_full`).
pub(crate) fn probe_png_with_options(
    data: &[u8],
    opts: &ProbeOptions<'_>,
) -> crate::error::Result<PngInfo> {
    if let Some(stop) = opts.stop {
        stop.check().map_err(|e| at!(PngError::from(e)))?;
    }
    if data.len() < 8 || data[..8] != PNG_SIGNATURE {
        return Err(at!(PngError::NotPng("missing PNG signature".into())));
    }

    let mut chunks = ChunkIter::new_with_config(data, opts.skip_critical_crc);

    let ihdr_chunk = chunks
        .next()
        .ok_or_else(|| at!(PngError::Truncated("empty PNG".into())))??;
    if ihdr_chunk.chunk_type != *b"IHDR" {
        return Err(at!(PngError::Decode("first chunk is not IHDR".into())));
    }
    // Probing reads metadata only and never sizes a row buffer, so it does
    // not apply the platform row-size bound: a valid header must probe on
    // every pointer width, and `decode_apng` (which probes first) must reach
    // the decoder's limit check rather than fail here with `OutOfMemory`.
    let ihdr = Ihdr::parse_fields(ihdr_chunk.data)?;

    let mut ancillary = PngAncillary {
        skip_icc: !opts.allow_icc,
        skip_exif: !opts.allow_exif,
        skip_xmp: !opts.allow_xmp,
        max_memory_bytes: opts.max_memory_bytes,
        max_frames: opts.max_frames,
        ..PngAncillary::default()
    };
    let mut idat_bytes: u64 = 0;
    for chunk_result in &mut chunks {
        if let Some(stop) = opts.stop {
            stop.check().map_err(|e| at!(PngError::from(e)))?;
        }
        let chunk = chunk_result?;
        match &chunk.chunk_type {
            b"IDAT" => {
                idat_bytes = idat_bytes.saturating_add(chunk.data.len() as u64);
                break;
            }
            b"IEND" => return Ok(build_png_info(&ihdr, &mut ancillary)),
            _ => {
                ancillary.collect(&chunk)?;
            }
        }
    }

    // Also scan post-IDAT chunks for late metadata (and sum remaining IDAT
    // and APNG fdAT lengths so `compressed_data_size` matches `detect::probe`).
    for chunk_result in chunks {
        if let Some(stop) = opts.stop {
            stop.check().map_err(|e| at!(PngError::from(e)))?;
        }
        let chunk = chunk_result?;
        match &chunk.chunk_type {
            b"IEND" => break,
            b"IDAT" => {
                idat_bytes = idat_bytes.saturating_add(chunk.data.len() as u64);
            }
            b"fdAT" => {
                idat_bytes = idat_bytes.saturating_add(chunk.data.len() as u64);
                ancillary.collect_late_checked(&chunk)?;
            }
            _ => {
                ancillary.collect_late_checked(&chunk)?;
            }
        }
    }
    ancillary.idat_bytes = idat_bytes;

    Ok(build_png_info(&ihdr, &mut ancillary))
}

// ── One-shot single-IDAT inflate helpers ────────────────────────────

/// Adapter forwarding `&dyn enough::Stop` into APIs taking `impl enough::Stop`.
pub(crate) struct StopRef<'a>(pub(crate) &'a dyn Stop);

impl enough::Stop for StopRef<'_> {
    #[inline]
    fn check(&self) -> Result<(), enough::StopReason> {
        self.0.check()
    }

    #[inline]
    fn may_stop(&self) -> bool {
        self.0.may_stop()
    }
}

/// If the PNG's IDAT run consists of a single IDAT chunk starting at
/// `first_idat_pos`, return its payload slice directly (zero-copy).
///
/// The first IDAT chunk's header and (when `!skip_critical_chunk_crc`) CRC
/// were already validated by `parse_header`.
pub(crate) fn single_idat_slice(file_data: &[u8], first_idat_pos: usize) -> Option<&[u8]> {
    let hdr = file_data.get(first_idat_pos..first_idat_pos.checked_add(8)?)?;
    if &hdr[4..8] != b"IDAT" {
        return None;
    }
    let len = u32::from_be_bytes(hdr[..4].try_into().unwrap()) as usize;
    let data_start = first_idat_pos + 8;
    let data_end = data_start.checked_add(len)?;
    let next_pos = data_end.checked_add(4)?;
    if next_pos > file_data.len() {
        return None;
    }
    // Check if another IDAT chunk immediately follows.
    if let Some(next_hdr) = file_data.get(next_pos..next_pos.checked_add(8)?)
        && &next_hdr[4..8] == b"IDAT"
    {
        return None;
    }
    Some(&file_data[data_start..data_end])
}

/// Outcome of a single-IDAT one-shot inflate attempt.
pub(crate) enum OneshotOutcome {
    /// All `expected_filtered` bytes were inflated cleanly into `out`.
    Done { checksum_matched: Option<bool> },
    /// Fall back to streaming `RowDecoder` (trailing data, error, or mismatch
    /// so every strict/lenient error and warning matches streaming identically).
    Fallback,
}

#[inline]
pub(crate) fn checksum_policy_for(
    skip_decompression_checksum: bool,
    ignore_warnings: bool,
) -> zenflate::ChecksumPolicy {
    if !skip_decompression_checksum {
        zenflate::ChecksumPolicy::Verify
    } else if ignore_warnings {
        zenflate::ChecksumPolicy::Ignore
    } else {
        zenflate::ChecksumPolicy::Report
    }
}

/// Try single-IDAT one-shot inflate directly into `out[..expected_filtered]`.
///
/// Eliminates `StreamDecompressor`'s 320 KiB buffer allocation, 32 KiB staging
/// `fill_input` memmoves on every DEFLATE block header, and lookback
/// compaction. Falls back cleanly to `StreamDecompressor` on any non-cancel
/// error or short/overflow output so corrupt/truncated/trailing-data streams
/// behave identically to streaming.
pub(crate) fn try_oneshot_inflate(
    idat: &[u8],
    out: &mut [u8],
    expected_filtered: usize,
    policy: zenflate::ChecksumPolicy,
    cancel: &dyn Stop,
) -> crate::error::Result<OneshotOutcome> {
    if out.len() < expected_filtered {
        return Ok(OneshotOutcome::Fallback);
    }
    let mut decompressor = zenflate::Decompressor::new().with_checksum(policy);
    match decompressor.zlib_decompress(idat, &mut out[..expected_filtered], StopRef(cancel)) {
        Ok(outcome) if outcome.output_written == expected_filtered => Ok(OneshotOutcome::Done {
            checksum_matched: decompressor.checksum_matched(),
        }),
        Ok(_) => Ok(OneshotOutcome::Fallback),
        Err(zenflate::DecompressionError::Stopped(reason)) => Err(at!(PngError::from(reason))),
        Err(_) => Ok(OneshotOutcome::Fallback),
    }
}

/// Unfilter `height` filtered rows staged at the tail of `out`
/// (`out[tail_start..tail_start + height * stride]`) and expand each row
/// straight into `out[y * out_row_bytes..(y + 1) * out_row_bytes]`.
///
/// Sound whenever `out_row_bytes >= stride` and `tail_start + height * stride <= out.len()`
/// (with `height * out_row_bytes <= tail_start + height * stride`), so writing row `y`
/// never catches up to reading row `y + 1`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn unfilter_tail_and_expand(
    out: &mut [u8],
    tail_start: usize,
    height: usize,
    stride: usize,
    raw_row_bytes: usize,
    out_row_bytes: usize,
    bpp: usize,
    expander: &RowExpander,
    alloc_pref: zencodec::resources::AllocPreference,
    pulse: &dyn how_far::Pulse,
) -> crate::error::Result<()> {
    debug_assert!(out_row_bytes >= stride);
    debug_assert!(tail_start + height * stride <= out.len());
    if height == 0 {
        return Ok(());
    }
    let mut prev = crate::alloc_util::alloc_zeroed(alloc_pref, false, raw_row_bytes)?;
    let mut cur = crate::alloc_util::alloc_zeroed(alloc_pref, false, raw_row_bytes)?;
    let observe = pulse.may_report() || pulse.may_stop();
    let row_pace = (height as u64 / 32).clamp(1, 16);
    let mut paced = how_far::Paced::new(pulse, row_pace);
    for y in 0..height {
        let f_off = tail_start + y * stride;
        let fb = out[f_off];
        if y == 0 {
            row::unfilter_first_row_from(fb, &out[f_off + 1..f_off + stride], &mut cur, bpp)?;
        } else {
            row::unfilter_row_from(fb, &out[f_off + 1..f_off + stride], &mut cur, &prev, bpp)?;
        }
        let dst_off = y * out_row_bytes;
        expander.expand(&cur, &mut out[dst_off..dst_off + out_row_bytes]);
        core::mem::swap(&mut cur, &mut prev);
        if observe {
            paced.step(1).map_err(|e| at!(PngError::from(e)))?;
        }
    }
    if observe {
        paced.finish().map_err(|e| at!(PngError::from(e)))?;
    }
    Ok(())
}

// ── Full decode ─────────────────────────────────────────────────────

/// Decode PNG to pixels using our own decoder.
#[cfg(test)]
pub(crate) fn decode_png(
    data: &[u8],
    limits: &crate::decode::PngDecodeConfig,
    cancel: &dyn Stop,
) -> crate::error::Result<PngDecodeOutput> {
    let pulse = how_far::StopOnly::borrowed(cancel);
    decode_png_with_pulse(data, limits, &pulse)
}

/// Decode PNG to pixels while reporting progress and checking cancellation on `pulse`.
pub(crate) fn decode_png_with_pulse(
    data: &[u8],
    limits: &crate::decode::PngDecodeConfig,
    pulse: &dyn how_far::Pulse,
) -> crate::error::Result<PngDecodeOutput> {
    use how_far::{Paced, PhaseSpec, Total};

    pulse.check().map_err(|e| at!(PngError::from(e)))?;
    // Check for interlacing first
    if data.len() >= 29 && data[..8] == PNG_SIGNATURE {
        let interlace = data[28]; // IHDR interlace byte
        if interlace == 1 {
            return decode_interlaced_to_output(data, limits, pulse);
        }
    }

    let parsed = row::parse_header(data, limits)?;
    let ihdr = parsed.ihdr;
    let has_trns = parsed.ancillary.trns.is_some();

    let w = ihdr.width as usize;
    let h = ihdr.height as usize;
    let alloc_pref = limits.alloc_pref;

    // Fast path: RGBA8 or RGB8 without tRNS — raw unfiltered data IS the output.
    // Rows unfilter straight into the output buffer; no post-processing or cast copy.
    let is_passthrough =
        !has_trns && ihdr.bit_depth == 8 && (ihdr.color_type == 6 || ihdr.color_type == 2); // RGBA8 or RGB8

    if is_passthrough {
        let raw_row_bytes = ihdr.raw_row_bytes()?;
        let total = raw_row_bytes.checked_mul(h).ok_or_else(|| {
            at!(PngError::OutOfMemory(
                "image too large for this platform".into()
            ))
        })?;
        let stride = parsed.stride; // raw_row_bytes + 1 (filter byte)
        let bpp = parsed.bpp;
        let first_idat_pos = parsed.first_idat_pos;

        enum PassthroughDone<'a> {
            Direct {
                all_pixels: Vec<u8>,
                parsed: row::ParsedHeader,
            },
            Streamed {
                all_pixels: Vec<u8>,
                reader: RowDecoder<'a>,
            },
        }

        let done = crate::error::run_single_stage(
            pulse,
            PhaseSpec::new("decode", 1, Total::Exact(h as u64)),
            |stage_pulse| -> crate::error::Result<PassthroughDone<'_>> {
                // Try stored-block fast path before allocating a StreamDecompressor.
                if let Some(all_pixels) = try_decode_stored(
                    data,
                    first_idat_pos,
                    limits.skip_critical_chunk_crc,
                    limits.skip_decompression_checksum,
                    h,
                    stride,
                    raw_row_bytes,
                    bpp,
                    alloc_pref,
                    stage_pulse,
                ) {
                    return Ok(PassthroughDone::Direct {
                        all_pixels: all_pixels?,
                        parsed,
                    });
                }

                // Parallel `iDOT` decode: run before constructing StreamDecompressor.
                #[cfg(not(target_arch = "wasm32"))]
                let want_idot = parsed.idot.as_deref().is_some_and(|segs| {
                    idot::plan_workers(segs, stride, limits.max_threads, None).is_some()
                });
                #[cfg(target_arch = "wasm32")]
                let want_idot = false;

                if want_idot {
                    let mut all_pixels = crate::alloc_util::alloc_zeroed(alloc_pref, true, total)?;
                    if matches!(
                        try_idot_parallel_parsed(
                            data,
                            &ihdr,
                            parsed.idot.as_deref(),
                            limits,
                            idot::Sink::Raw,
                            &mut all_pixels,
                            raw_row_bytes,
                            stage_pulse,
                        )?,
                        idot::Outcome::Done
                    ) {
                        return Ok(PassthroughDone::Direct { all_pixels, parsed });
                    }
                }

                // Standard streaming / 2t pipelined path. (One-shot passthrough was
                // measured slower than L2-resident streaming on 12 MP RGB8 images
                // because inflating 36 MiB into RAM and re-sweeping to unfilter exceeds
                // L3 cache.)
                let pipelined = pipeline::worth_it(&ihdr, limits.max_threads);
                let mut reader =
                    RowDecoder::from_parsed(Cow::Borrowed(data), parsed, limits, false)?;
                let mut all_pixels = crate::alloc_util::alloc_zeroed(alloc_pref, true, total)?;
                let row_pace = (h as u64 / 32).clamp(1, 16);

                // `pipeline::run` and its thread code are never instantiated on wasm32.
                #[cfg(not(target_arch = "wasm32"))]
                if pipelined {
                    let bpp = reader.bpp();
                    reader = pipeline::run(reader, h, stage_pulse, |y, f| {
                        pipeline::unfilter_into(&mut all_pixels, y, raw_row_bytes, f, bpp)
                    })?;
                    return Ok(PassthroughDone::Streamed { all_pixels, reader });
                }

                let observe = stage_pulse.may_report() || stage_pulse.may_stop();
                let mut paced = Paced::new(stage_pulse, row_pace);
                // Row 0: implicit all-zero predecessor (zero scratch allocation).
                if h > 0 {
                    match reader.next_first_raw_row_direct_with_pulse(
                        &mut all_pixels[..raw_row_bytes],
                        stage_pulse,
                    ) {
                        Some(Ok(())) => {}
                        Some(Err(e)) => return Err(e),
                        None => {
                            return Err(at!(PngError::Truncated(
                                "image data ends at row 0".into()
                            )));
                        }
                    }
                    if observe {
                        paced.step(1).map_err(|e| at!(PngError::from(e)))?;
                    }
                }

                // Rows 1..h: prev is the previous row in the output buffer
                for y in 1..h {
                    let (prev_part, cur_part) = all_pixels.split_at_mut(y * raw_row_bytes);
                    let prev = &prev_part[(y - 1) * raw_row_bytes..];
                    let dest = &mut cur_part[..raw_row_bytes];
                    match reader.next_raw_row_direct_with_pulse(dest, prev, stage_pulse) {
                        Some(Ok(())) => {}
                        Some(Err(e)) => return Err(e),
                        None => {
                            return Err(at!(PngError::Truncated(alloc::format!(
                                "image data ends at row {y}"
                            ))));
                        }
                    }
                    if observe {
                        paced.step(1).map_err(|e| at!(PngError::from(e)))?;
                    }
                }
                if observe {
                    paced.finish().map_err(|e| at!(PngError::from(e)))?;
                }
                reader.finish_stream_with_pulse(stage_pulse)?;
                Ok(PassthroughDone::Streamed { all_pixels, reader })
            },
        )?;

        return match done {
            PassthroughDone::Direct {
                all_pixels,
                mut parsed,
            } => {
                let mut warnings = parsed.chunk_warnings;
                row::finish_metadata_from_data(
                    data,
                    first_idat_pos,
                    &mut parsed.ancillary,
                    limits.skip_critical_chunk_crc,
                    &mut warnings,
                );
                let info = build_png_info(&ihdr, &mut parsed.ancillary);
                warnings.extend(crate::decode::detect_color_warnings(
                    parsed.ancillary.srgb_intent,
                    parsed.ancillary.gamma,
                    parsed.ancillary.chrm.as_ref(),
                    parsed.ancillary.cicp.as_ref(),
                    parsed.ancillary.icc_profile.as_deref(),
                ));
                let pixels =
                    build_pixel_buffer(&ihdr, &parsed.ancillary, OutBuf::U8(all_pixels), w, h)?;
                Ok(PngDecodeOutput {
                    pixels,
                    info,
                    warnings,
                })
            }
            PassthroughDone::Streamed {
                all_pixels,
                mut reader,
            } => {
                reader.finish_metadata();
                let mut warnings = reader.collect_decode_warnings();
                let ancillary = reader.ancillary_mut();
                let info = build_png_info(&ihdr, ancillary);
                warnings.extend(crate::decode::detect_color_warnings(
                    ancillary.srgb_intent,
                    ancillary.gamma,
                    ancillary.chrm.as_ref(),
                    ancillary.cicp.as_ref(),
                    ancillary.icc_profile.as_deref(),
                ));
                let pixels = build_pixel_buffer(&ihdr, ancillary, OutBuf::U8(all_pixels), w, h)?;
                Ok(PngDecodeOutput {
                    pixels,
                    info,
                    warnings,
                })
            }
        };
    }

    // General path for all other formats: each unfiltered row is expanded
    // straight into its slot in the output buffer.
    let expander = RowExpander::new(&ihdr, &parsed.ancillary)?;
    let out_row_bytes = expander.out_row_bytes();
    let out_total = out_row_bytes.checked_mul(h).ok_or_else(|| {
        at!(PngError::OutOfMemory(
            "image too large for this platform".into()
        ))
    })?;
    let stride = parsed.stride;
    let bpp = parsed.bpp;
    let first_idat_pos = parsed.first_idat_pos;
    let raw_row_bytes = ihdr.raw_row_bytes()?;

    // Full-image buffer sized from the (untrusted) IHDR → default fallible.
    let mut buf = OutBuf::alloc(alloc_pref, out_total, ihdr.bit_depth == 16)?;

    enum GeneralDone<'a> {
        Direct {
            parsed: row::ParsedHeader,
            checksum_matched: Option<bool>,
        },
        Streamed(RowDecoder<'a>),
    }

    let done = crate::error::run_single_stage(
        pulse,
        PhaseSpec::new("decode", 1, Total::Exact(h as u64)),
        |stage_pulse| -> crate::error::Result<GeneralDone<'_>> {
            // Parallel decode of an `iDOT` segment table, when present and worth it.
            let sink = if expander.is_copy() {
                idot::Sink::Raw
            } else {
                idot::Sink::Post {
                    expander: &expander,
                }
            };
            if matches!(
                try_idot_parallel_parsed(
                    data,
                    &ihdr,
                    parsed.idot.as_deref(),
                    limits,
                    sink,
                    buf.bytes_mut(),
                    out_row_bytes,
                    stage_pulse,
                )?,
                idot::Outcome::Done
            ) {
                return Ok(GeneralDone::Direct {
                    parsed,
                    checksum_matched: None,
                });
            }

            let pipelined = pipeline::worth_it(&ihdr, limits.max_threads);

            // Single-IDAT one-shot tail-of-buffer fast path for expanding formats
            // (e.g. Palette8 → RGB8/RGBA8, Gray+tRNS, RGB+tRNS, PackedGray) where the
            // filtered stream fits in the tail of the output buffer with zero extra alloc.
            if !pipelined
                && !expander.is_copy()
                && out_row_bytes >= stride
                && h > 0
                && let Some(idat) = single_idat_slice(data, first_idat_pos)
                && let Some(filtered_total) = stride.checked_mul(h)
                && filtered_total <= out_total
            {
                let tail_start = out_total - filtered_total;
                let policy = checksum_policy_for(limits.skip_decompression_checksum, false);
                if let OneshotOutcome::Done { checksum_matched } = try_oneshot_inflate(
                    idat,
                    &mut buf.bytes_mut()[tail_start..out_total],
                    filtered_total,
                    policy,
                    stage_pulse,
                )? {
                    unfilter_tail_and_expand(
                        buf.bytes_mut(),
                        tail_start,
                        h,
                        stride,
                        raw_row_bytes,
                        out_row_bytes,
                        bpp,
                        &expander,
                        alloc_pref,
                        stage_pulse,
                    )?;
                    return Ok(GeneralDone::Direct {
                        parsed,
                        checksum_matched,
                    });
                }
            }

            let mut reader = RowDecoder::from_parsed(Cow::Borrowed(data), parsed, limits, false)?;
            let row_pace = (h as u64 / 32).clamp(1, 16);

            // `pipeline::run` and its thread code are never instantiated on wasm32.
            #[cfg(not(target_arch = "wasm32"))]
            if pipelined {
                let bpp = reader.bpp();
                let out = buf.bytes_mut();
                if expander.is_copy() {
                    reader = pipeline::run(reader, h, stage_pulse, |y, f| {
                        pipeline::unfilter_into(out, y, out_row_bytes, f, bpp)
                    })?;
                } else {
                    let mut prev = alloc::vec![0u8; raw_row_bytes];
                    let mut cur = alloc::vec![0u8; raw_row_bytes];
                    reader = pipeline::run(reader, h, stage_pulse, |y, f| {
                        if y == 0 {
                            row::unfilter_first_row_from(f[0], &f[1..], &mut cur, bpp)?;
                        } else {
                            row::unfilter_row_from(f[0], &f[1..], &mut cur, &prev, bpp)?;
                        }
                        expander.expand(&cur, &mut out[y * out_row_bytes..(y + 1) * out_row_bytes]);
                        core::mem::swap(&mut cur, &mut prev);
                        Ok(())
                    })?;
                }
                return Ok(GeneralDone::Streamed(reader));
            }

            let out = buf.bytes_mut();
            let end = |y: usize| {
                at!(PngError::Truncated(alloc::format!(
                    "image data ends at row {y}"
                )))
            };
            let observe = stage_pulse.may_report() || stage_pulse.may_stop();
            let mut paced = Paced::new(stage_pulse, row_pace);
            if expander.is_copy() {
                // Output rows are the raw rows: unfilter in place, using the
                // previous output row as the filter's predecessor.
                if h > 0 {
                    match reader.next_first_raw_row_direct_with_pulse(
                        &mut out[..out_row_bytes],
                        stage_pulse,
                    ) {
                        Some(r) => r?,
                        None => return Err(end(0)),
                    }
                    if observe {
                        paced.step(1).map_err(|e| at!(PngError::from(e)))?;
                    }
                }
                for y in 1..h {
                    let (done, rest) = out.split_at_mut(y * out_row_bytes);
                    let prev = &done[(y - 1) * out_row_bytes..];
                    match reader.next_raw_row_direct_with_pulse(
                        &mut rest[..out_row_bytes],
                        prev,
                        stage_pulse,
                    ) {
                        Some(r) => r?,
                        None => return Err(end(y)),
                    }
                    if observe {
                        paced.step(1).map_err(|e| at!(PngError::from(e)))?;
                    }
                }
            } else {
                for (y, row) in out.chunks_exact_mut(out_row_bytes).enumerate() {
                    match reader.next_raw_row_with_pulse(stage_pulse) {
                        Some(r) => expander.expand(r?, row),
                        None => return Err(end(y)),
                    }
                    if observe {
                        paced.step(1).map_err(|e| at!(PngError::from(e)))?;
                    }
                }
            }
            if observe {
                paced.finish().map_err(|e| at!(PngError::from(e)))?;
            }
            reader.finish_stream_with_pulse(stage_pulse)?;
            Ok(GeneralDone::Streamed(reader))
        },
    )?;

    match done {
        GeneralDone::Direct {
            mut parsed,
            checksum_matched,
        } => {
            let mut warnings = parsed.chunk_warnings;
            row::finish_metadata_from_data(
                data,
                first_idat_pos,
                &mut parsed.ancillary,
                limits.skip_critical_chunk_crc,
                &mut warnings,
            );
            if checksum_matched == Some(false) {
                warnings.push(crate::decode::PngWarning::DecompressionChecksumSkipped);
            }
            let info = build_png_info(&ihdr, &mut parsed.ancillary);
            let pixels = build_pixel_buffer(&ihdr, &parsed.ancillary, buf, w, h)?;
            warnings.extend(crate::decode::detect_color_warnings(
                parsed.ancillary.srgb_intent,
                parsed.ancillary.gamma,
                parsed.ancillary.chrm.as_ref(),
                parsed.ancillary.cicp.as_ref(),
                parsed.ancillary.icc_profile.as_deref(),
            ));
            Ok(PngDecodeOutput {
                pixels,
                info,
                warnings,
            })
        }
        GeneralDone::Streamed(mut reader) => {
            reader.finish_metadata();
            let mut warnings = reader.collect_decode_warnings();
            let ancillary = reader.ancillary_mut();
            let info = build_png_info(&ihdr, ancillary);
            let pixels = build_pixel_buffer(&ihdr, ancillary, buf, w, h)?;
            warnings.extend(crate::decode::detect_color_warnings(
                ancillary.srgb_intent,
                ancillary.gamma,
                ancillary.chrm.as_ref(),
                ancillary.cicp.as_ref(),
                ancillary.icc_profile.as_deref(),
            ));
            Ok(PngDecodeOutput {
                pixels,
                info,
                warnings,
            })
        }
    }
}

/// Run the `iDOT` parallel decoder if the file has a usable segment table and
/// the image is large enough. `Fallback` means "decode serially".
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_idot_parallel_parsed(
    data: &[u8],
    ihdr: &Ihdr,
    segs: Option<&[idot::IdotSegment]>,
    limits: &crate::decode::PngDecodeConfig,
    sink: idot::Sink<'_>,
    out: &mut [u8],
    dst_stride: usize,
    pulse: &dyn how_far::Pulse,
) -> crate::error::Result<idot::Outcome> {
    // wasm32 never plans parallel workers (`idot::plan_workers` is `None`
    // there); returning early also keeps `decode_parallel`'s thread code out
    // of wasm builds entirely.
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (data, ihdr, segs, limits, sink, out, dst_stride, pulse);
        return Ok(idot::Outcome::Fallback);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let Some(segs) = segs else {
            return Ok(idot::Outcome::Fallback);
        };
        let stride = ihdr.stride()?;
        // Cheap size/thread check first; only then look up core tiers.
        let Some(free) = idot::plan_workers(segs, stride, limits.max_threads, None) else {
            return Ok(idot::Outcome::Fallback);
        };
        // One segment per worker leaves no room for load balancing, so a strip
        // on a slow core delays the whole image: keep those workers on the
        // fastest core tier — but only while they fill at most half of it
        // (filling the whole tier measured slower than spreading out). With more
        // segments than workers, the work queue balances on its own and every
        // core helps. See docs/IDOT_PARALLEL_PNG.md ("Core tiers").
        let (workers, pin) = if free >= segs.len() {
            match crate::affinity::worker_pin() {
                Some(p) if segs.len() * 2 <= p.cpus() => (segs.len(), Some(p)),
                _ => (free, None),
            }
        } else {
            (free, None)
        };
        idot::decode_parallel(
            data,
            ihdr,
            segs,
            workers,
            sink,
            out,
            dst_stride,
            limits.skip_critical_chunk_crc,
            pin.as_ref(),
            pulse,
        )
    }
}

/// Try to decode a stored-block (uncompressed) zlib stream directly, bypassing
/// the full inflate engine. Returns `None` if the stream uses actual compression.
///
/// Stored DEFLATE blocks are: `[BFINAL|0x00] [LEN_LO LEN_HI NLEN_LO NLEN_HI] [data...]`
/// The zlib wrapper adds a 2-byte header and 4-byte Adler-32 trailer.
///
/// This strips block headers and copies pixel data directly from the zlib stream
/// into the output buffer, then unfilters in-place.
/// Result from the stored-block fast path.
/// Stored-block fast path into a caller-provided strided destination buffer.
///
/// Returns `None` if the zlib stream uses actual compression (not stored blocks).
/// Writes `height` rows of `raw_row_bytes` at `y * dst_stride`, leaving any
/// padding bytes untouched.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_decode_stored_into(
    file_data: &[u8],
    first_idat_pos: usize,
    skip_crc: bool,
    skip_adler: bool,
    height: usize,
    stride: usize, // raw_row_bytes + 1 (filter byte)
    raw_row_bytes: usize,
    dst: &mut [u8],
    dst_stride: usize,
    bpp: usize,
    alloc_pref: zencodec::resources::AllocPreference,
    pulse: &dyn how_far::Pulse,
) -> Option<crate::error::Result<()>> {
    let (zlib_owned, zlib_ref, spans) = match parse_stored_stream(
        file_data,
        first_idat_pos,
        skip_crc,
        skip_adler,
        height,
        stride,
        alloc_pref,
    )? {
        Ok(parsed) => parsed,
        Err(e) => return Some(Err(e)),
    };
    let zlib: &[u8] = match zlib_ref {
        Some(slice) => slice,
        None => &zlib_owned,
    };

    let mut cursor = SpanCursor::new(&spans);
    let observe = pulse.may_report() || pulse.may_stop();
    let row_pace = (height as u64 / 32).clamp(1, 16);
    let mut paced = how_far::Paced::new(pulse, row_pace);

    for y in 0..height {
        let fb = cursor.read_byte(zlib);
        let dest_start = y * dst_stride;
        cursor.read_into(zlib, &mut dst[dest_start..dest_start + raw_row_bytes]);

        if fb != 0 {
            if y == 0 {
                if let Err(e) = row::unfilter_first_row(fb, &mut dst[..raw_row_bytes], bpp) {
                    return Some(Err(e));
                }
            } else {
                let (prev_part, cur_part) = dst.split_at_mut(dest_start);
                let prev_start = (y - 1) * dst_stride;
                let prev = &prev_part[prev_start..prev_start + raw_row_bytes];
                if let Err(e) = row::unfilter_row(fb, &mut cur_part[..raw_row_bytes], prev, bpp) {
                    return Some(Err(e));
                }
            }
        }
        if observe && let Err(e) = paced.step(1) {
            return Some(Err(at!(PngError::from(e))));
        }
    }
    if observe && let Err(e) = paced.finish() {
        return Some(Err(at!(PngError::from(e))));
    }

    Some(Ok(()))
}

#[allow(clippy::too_many_arguments)]
fn try_decode_stored(
    file_data: &[u8],
    first_idat_pos: usize,
    skip_crc: bool,
    skip_adler: bool,
    height: usize,
    stride: usize, // raw_row_bytes + 1 (filter byte)
    raw_row_bytes: usize,
    bpp: usize,
    alloc_pref: zencodec::resources::AllocPreference,
    pulse: &dyn how_far::Pulse,
) -> Option<crate::error::Result<Vec<u8>>> {
    let (zlib_owned, zlib_ref, spans) = match parse_stored_stream(
        file_data,
        first_idat_pos,
        skip_crc,
        skip_adler,
        height,
        stride,
        alloc_pref,
    )? {
        Ok(parsed) => parsed,
        Err(e) => return Some(Err(e)),
    };
    let zlib: &[u8] = match zlib_ref {
        Some(slice) => slice,
        None => &zlib_owned,
    };

    // Full-image buffer sized from (untrusted) IHDR dimensions → default
    // fallible; the one-row `zeros` scratch is bounded by the row width →
    // default infallible.
    let Some(total_pixels) = raw_row_bytes.checked_mul(height) else {
        return Some(Err(at!(PngError::OutOfMemory(
            "image too large for this platform".into()
        ))));
    };
    let mut all_pixels = match crate::alloc_util::alloc_zeroed(alloc_pref, true, total_pixels) {
        Ok(v) => v,
        Err(e) => return Some(Err(e)),
    };

    let mut cursor = SpanCursor::new(&spans);
    let observe = pulse.may_report() || pulse.may_stop();
    let row_pace = (height as u64 / 32).clamp(1, 16);
    let mut paced = how_far::Paced::new(pulse, row_pace);

    for y in 0..height {
        // Read filter byte
        let fb = cursor.read_byte(zlib);

        // Copy row data into output
        let dest_start = y * raw_row_bytes;
        cursor.read_into(
            zlib,
            &mut all_pixels[dest_start..dest_start + raw_row_bytes],
        );

        // Unfilter if needed
        if fb != 0 {
            if y == 0 {
                if let Err(e) = row::unfilter_first_row(fb, &mut all_pixels[..raw_row_bytes], bpp) {
                    return Some(Err(e));
                }
            } else {
                let (prev_part, cur_part) = all_pixels.split_at_mut(y * raw_row_bytes);
                let prev = &prev_part[(y - 1) * raw_row_bytes..];
                if let Err(e) = row::unfilter_row(fb, &mut cur_part[..raw_row_bytes], prev, bpp) {
                    return Some(Err(e));
                }
            }
        }
        if observe && let Err(e) = paced.step(1) {
            return Some(Err(at!(PngError::from(e))));
        }
    }
    if observe && let Err(e) = paced.finish() {
        return Some(Err(at!(PngError::from(e))));
    }

    Some(Ok(all_pixels))
}

type StoredSpans<'a> = (Vec<u8>, Option<&'a [u8]>, Vec<(usize, usize)>);

#[allow(clippy::too_many_arguments)]
fn parse_stored_stream<'a>(
    file_data: &'a [u8],
    first_idat_pos: usize,
    skip_crc: bool,
    skip_adler: bool,
    height: usize,
    stride: usize,
    alloc_pref: zencodec::resources::AllocPreference,
) -> Option<crate::error::Result<StoredSpans<'a>>> {
    // Quick bail on compressed first IDAT before walking/CRC'ing chunks: check
    // zlib CM=8 and first block BTYPE=00 when payload has at least 3 bytes.
    if let Some(hdr) = file_data.get(first_idat_pos..first_idat_pos.checked_add(8)?) {
        let len = u32::from_be_bytes(hdr[..4].try_into().unwrap()) as usize;
        if let Some(payload) = file_data.get(first_idat_pos + 8..first_idat_pos + 8 + len.min(3))
            && payload.len() >= 3
            && (payload[0] & 0x0F != 8 || payload[2] & 0x06 != 0)
        {
            return None;
        }
    }

    // Collect IDAT chunk payload slices (the zlib stream, possibly split across chunks).
    let mut idat_slices: Vec<&'a [u8]> = Vec::new();
    let mut pos = first_idat_pos;
    while pos + 12 <= file_data.len() {
        let length = u32::from_be_bytes(file_data[pos..pos + 4].try_into().unwrap()) as usize;
        let chunk_type: [u8; 4] = file_data[pos + 4..pos + 8].try_into().unwrap();
        let data_start = pos + 8;
        let Some(data_end) = data_start.checked_add(length) else {
            break;
        };
        let Some(crc_end) = data_end.checked_add(4) else {
            break;
        };
        if crc_end > file_data.len() {
            break;
        }
        if chunk_type != *b"IDAT" {
            break;
        }
        if !skip_crc {
            let stored_crc = u32::from_be_bytes(file_data[data_end..crc_end].try_into().unwrap());
            let computed = zenflate::crc32(
                zenflate::crc32(0, &chunk_type),
                &file_data[data_start..data_end],
            );
            if stored_crc != computed {
                return Some(Err(at!(PngError::Decode(
                    "CRC mismatch in IDAT chunk".into()
                ))));
            }
        }
        idat_slices.push(&file_data[data_start..data_end]);
        pos = crc_end;
    }

    if idat_slices.is_empty() {
        return None;
    }

    // Build a contiguous view of the zlib stream.
    // For single-IDAT PNGs (common), this is zero-copy.
    let (zlib_owned, zlib_ref): (Vec<u8>, Option<&'a [u8]>) = if idat_slices.len() == 1 {
        (Vec::new(), Some(idat_slices[0]))
    } else {
        // Quick bail on compressed multi-IDAT before concatenating payloads!
        let first = idat_slices[0];
        if first.len() >= 3 && (first[0] & 0x0F != 8 || first[2] & 0x06 != 0) {
            return None;
        }
        // Concatenated IDAT payloads — sized from (untrusted) chunk lengths →
        // default fallible.
        let total: usize = idat_slices.iter().map(|s| s.len()).sum();
        let mut v = match crate::alloc_util::vec_with_capacity(alloc_pref, true, total) {
            Ok(v) => v,
            Err(e) => return Some(Err(e)),
        };
        for s in &idat_slices {
            v.extend_from_slice(s);
        }
        (v, None)
    };
    let zlib: &[u8] = match zlib_ref {
        Some(slice) => slice,
        None => &zlib_owned,
    };

    // Need at least: zlib header (2) + block header (5) + adler32 (4)
    if zlib.len() < 11 {
        return None;
    }

    // Check zlib header: CM must be 8 (deflate)
    if zlib[0] & 0x0F != 8 {
        return None;
    }

    // Check first block is stored (BTYPE=00, bits 1-2 of first block byte)
    if zlib[2] & 0x06 != 0 {
        return None; // compressed — use full inflate
    }

    // Parse all stored blocks, collecting (offset, len) spans of payload data
    // within `zlib`. This avoids any intermediate allocation.
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut zpos = 2; // past zlib header
    let zlib_end = zlib.len() - 4; // before adler32 trailer

    loop {
        if zpos >= zlib_end {
            return Some(Err(at!(PngError::Truncated(
                "truncated stored block".into()
            ))));
        }
        let bfinal = zlib[zpos] & 0x01;
        let btype = (zlib[zpos] >> 1) & 0x03;
        if btype != 0 {
            return None; // not all stored blocks
        }
        zpos += 1;
        if zpos + 4 > zlib_end {
            return Some(Err(at!(PngError::Decode(
                "truncated stored block header".into(),
            ))));
        }
        let len = u16::from_le_bytes([zlib[zpos], zlib[zpos + 1]]) as usize;
        let nlen = u16::from_le_bytes([zlib[zpos + 2], zlib[zpos + 3]]) as usize;
        if len != (!nlen & 0xFFFF) {
            return Some(Err(at!(PngError::Decode(
                "stored block LEN/NLEN mismatch".into(),
            ))));
        }
        zpos += 4;
        if zpos + len > zlib_end {
            return Some(Err(at!(PngError::Decode(
                "truncated stored block data".into()
            ))));
        }
        if len > 0 {
            spans.push((zpos, len));
        }
        zpos += len;
        if bfinal != 0 {
            break;
        }
    }

    // Verify Adler-32 checksum from zlib trailer (skip entirely when not needed).
    if !skip_adler {
        let stored_adler = u32::from_be_bytes(zlib[zlib_end..zlib_end + 4].try_into().unwrap());
        let mut computed = zenflate::adler32(1, &[]);
        for &(start, len) in &spans {
            computed = zenflate::adler32(computed, &zlib[start..start + len]);
        }
        if stored_adler != computed {
            return Some(Err(at!(PngError::Decode(
                "Adler-32 checksum mismatch".into()
            ))));
        }
    }

    let total_payload: usize = spans.iter().map(|&(_, l)| l).sum();
    // `raw_row_bytes * height` was already range-checked by the caller, but
    // `stride * height` adds one byte per row and can wrap where that did not
    // (narrow on 64-bit, real on 32-bit) — keep both products checked.
    let Some(expected) = stride.checked_mul(height) else {
        return Some(Err(at!(PngError::OutOfMemory(
            "image too large for this platform".into()
        ))));
    };
    if total_payload < expected {
        return Some(Err(at!(PngError::Decode(alloc::format!(
            "stored data too short: {total_payload} < {expected}"
        )))));
    }

    Some(Ok((zlib_owned, zlib_ref, spans)))
}

/// Linear cursor over payload spans within a contiguous zlib buffer.
struct SpanCursor<'a> {
    spans: &'a [(usize, usize)],
    idx: usize,
    off: usize, // offset within current span
}

impl<'a> SpanCursor<'a> {
    fn new(spans: &'a [(usize, usize)]) -> Self {
        Self {
            spans,
            idx: 0,
            off: 0,
        }
    }

    fn read_byte(&mut self, zlib: &[u8]) -> u8 {
        while self.idx < self.spans.len() {
            let (start, len) = self.spans[self.idx];
            if self.off < len {
                let b = zlib[start + self.off];
                self.off += 1;
                return b;
            }
            self.idx += 1;
            self.off = 0;
        }
        0
    }

    fn read_into(&mut self, zlib: &[u8], dest: &mut [u8]) {
        let mut written = 0;
        while written < dest.len() && self.idx < self.spans.len() {
            let (start, len) = self.spans[self.idx];
            let avail = len - self.off;
            let n = avail.min(dest.len() - written);
            dest[written..written + n]
                .copy_from_slice(&zlib[start + self.off..start + self.off + n]);
            written += n;
            self.off += n;
            if self.off >= len {
                self.idx += 1;
                self.off = 0;
            }
        }
    }
}

/// Decode interlaced PNG to PngDecodeOutput.
fn decode_interlaced_to_output(
    data: &[u8],
    config: &crate::decode::PngDecodeConfig,
    pulse: &dyn how_far::Pulse,
) -> crate::error::Result<PngDecodeOutput> {
    let (ihdr, mut ancillary, pixels, _fmt, mut warnings) = decode_interlaced(data, config, pulse)?;
    let w = ihdr.width as usize;
    let h = ihdr.height as usize;
    let info = build_png_info(&ihdr, &mut ancillary);
    let pixel_data = build_pixel_data(&ihdr, &ancillary, pixels, w, h)?;

    warnings.extend(crate::decode::detect_color_warnings(
        ancillary.srgb_intent,
        ancillary.gamma,
        ancillary.chrm.as_ref(),
        ancillary.cicp.as_ref(),
        ancillary.icc_profile.as_deref(),
    ));

    Ok(PngDecodeOutput {
        pixels: pixel_data,
        info,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use imgref::ImgVec;
    /// Strict decoding must verify Adler-32 even when the footer lies far
    /// beyond the last row: here 400 KB of extra (valid) deflate output sits
    /// between the image rows and the corrupted checksum, more than one
    /// decode buffer, so only an explicit drain after the last row reaches it.
    /// Default decoding still decodes, with a checksum warning.
    #[test]
    fn strict_decode_verifies_adler_after_last_row() {
        let (w, h) = (64usize, 64usize);
        let mut raw = Vec::new();
        for y in 0..h {
            raw.push(0u8); // filter None
            raw.extend((0..w).map(|x| (x * 3 + y) as u8));
        }
        raw.extend(core::iter::repeat_n(7u8, 400 * 1024)); // trailing data
        let mut c = zenflate::Compressor::new(zenflate::CompressionLevel::new(6));
        let mut z = vec![0u8; zenflate::Compressor::zlib_compress_bound(raw.len())];
        let n = c.zlib_compress(&raw, &mut z, enough::Unstoppable).unwrap();
        z.truncate(n);
        let last = z.len() - 1;
        z[last] ^= 1; // corrupt Adler-32
        let mut png = crate::chunk::PNG_SIGNATURE.to_vec();
        let mut ihdr = [0u8; 13];
        ihdr[0..4].copy_from_slice(&(w as u32).to_be_bytes());
        ihdr[4..8].copy_from_slice(&(h as u32).to_be_bytes());
        ihdr[8] = 8; // gray8
        crate::chunk::write::write_chunk(&mut png, b"IHDR", &ihdr);
        crate::chunk::write::write_chunk(&mut png, b"IDAT", &z);
        crate::chunk::write::write_chunk(&mut png, b"IEND", &[]);

        let strict = crate::PngDecodeConfig::strict();
        assert!(crate::decode(&png, &strict, None).is_err());
        let out = crate::decode(&png, &crate::PngDecodeConfig::default(), None).unwrap();
        assert!(
            out.warnings
                .contains(&crate::decode::PngWarning::DecompressionChecksumSkipped),
            "default decode should warn about the checksum: {:?}",
            out.warnings
        );
    }

    use super::*;
    use crate::chunk::ihdr::Ihdr;
    use crate::decoder::postprocess::scale_to_8bit;
    use crate::decoder::row::unfilter_row;
    use alloc::vec;
    use enough::Unstoppable;
    use rgb::{Gray, Rgb, Rgba};
    use zenpixels::{ChannelOrder, GrayAlpha16, PixelBuf, SampleType};

    #[test]
    fn chunk_parser_validates_signature() {
        let result = decode_png(
            b"not a png",
            &crate::decode::PngDecodeConfig::none(),
            &Unstoppable,
        );
        assert!(result.is_err());
    }

    #[test]
    fn unfilter_none() {
        let mut row = vec![10, 20, 30];
        let prev = vec![0, 0, 0];
        unfilter_row(0, &mut row, &prev, 1).unwrap();
        assert_eq!(row, vec![10, 20, 30]);
    }

    #[test]
    fn unfilter_sub() {
        let mut row = vec![10, 5, 3];
        let prev = vec![0, 0, 0];
        unfilter_row(1, &mut row, &prev, 1).unwrap();
        assert_eq!(row, vec![10, 15, 18]);
    }

    #[test]
    fn unfilter_up() {
        let mut row = vec![10, 20, 30];
        let prev = vec![5, 10, 15];
        unfilter_row(2, &mut row, &prev, 1).unwrap();
        assert_eq!(row, vec![15, 30, 45]);
    }

    #[test]
    fn unfilter_average() {
        let mut row = vec![10, 5, 3];
        let prev = vec![0, 0, 0];
        unfilter_row(3, &mut row, &prev, 1).unwrap();
        // i=0: row[0] += prev[0] >> 1 = 10 + 0 = 10
        // i=1: row[1] += floor((row[0] + prev[1]) / 2) = 5 + 5 = 10
        // i=2: row[2] += floor((row[1] + prev[2]) / 2) = 3 + 5 = 8
        assert_eq!(row, vec![10, 10, 8]);
    }

    #[test]
    fn unfilter_paeth() {
        let mut row = vec![10, 5, 3];
        let prev = vec![0, 0, 0];
        unfilter_row(4, &mut row, &prev, 1).unwrap();
        // i=0: paeth(0, 0, 0) = 0, so 10 + 0 = 10
        // i=1: paeth(10, 0, 0) = 10, so 5 + 10 = 15
        // i=2: paeth(15, 0, 0) = 15, so 3 + 15 = 18
        assert_eq!(row, vec![10, 15, 18]);
    }

    #[test]
    fn ihdr_validates_color_type_bit_depth() {
        // Valid: Gray 8-bit
        assert!(Ihdr::parse(&make_ihdr(1, 1, 8, 0, 0)).is_ok());
        // Valid: Indexed 4-bit
        assert!(Ihdr::parse(&make_ihdr(1, 1, 4, 3, 0)).is_ok());
        // Invalid: RGB 4-bit
        assert!(Ihdr::parse(&make_ihdr(1, 1, 4, 2, 0)).is_err());
        // Invalid: Indexed 16-bit
        assert!(Ihdr::parse(&make_ihdr(1, 1, 16, 3, 0)).is_err());
    }

    fn make_ihdr(w: u32, h: u32, bit_depth: u8, color_type: u8, interlace: u8) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(&w.to_be_bytes());
        data.extend_from_slice(&h.to_be_bytes());
        data.push(bit_depth);
        data.push(color_type);
        data.push(0); // compression
        data.push(0); // filter
        data.push(interlace);
        data
    }

    #[test]
    fn scale_to_8bit_values() {
        assert_eq!(scale_to_8bit(0, 1), 0);
        assert_eq!(scale_to_8bit(1, 1), 255);
        assert_eq!(scale_to_8bit(0, 2), 0);
        assert_eq!(scale_to_8bit(1, 2), 85);
        assert_eq!(scale_to_8bit(3, 2), 255);
        assert_eq!(scale_to_8bit(0, 4), 0);
        assert_eq!(scale_to_8bit(15, 4), 255);
    }

    /// Regression test: decode all local Tier 1 fixtures from tests/regression/.
    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn regression_fixtures_decode() {
        let fixture_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/regression");
        assert!(
            fixture_dir.exists(),
            "regression fixture directory not found: {}",
            fixture_dir.display()
        );

        let mut tested = 0;
        let mut failures = Vec::new();

        for entry in std::fs::read_dir(&fixture_dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("png") {
                continue;
            }

            let filename = path.file_name().unwrap().to_str().unwrap().to_string();
            let data = std::fs::read(&path).unwrap();

            // Known-corrupt fixtures where our stricter validation is expected
            let known_corrupt = filename.contains("badadler");

            let our_result =
                decode_png(&data, &crate::decode::PngDecodeConfig::none(), &Unstoppable);
            let ref_result = decode_with_png_crate(&data);

            match (our_result, ref_result) {
                (Ok(ours), Ok(reference)) => {
                    let our_bytes = pixel_data_to_bytes(&ours.pixels);
                    let ref_bytes = pixel_data_to_bytes(&reference.pixels);
                    if our_bytes != ref_bytes {
                        let our_desc = format_pixel_data(&ours.pixels);
                        let ref_desc = format_pixel_data(&reference.pixels);
                        failures.push(alloc::format!(
                            "{}: pixel mismatch (ours={}, ref={}, our_len={}, ref_len={})",
                            filename,
                            our_desc,
                            ref_desc,
                            our_bytes.len(),
                            ref_bytes.len()
                        ));
                    } else {
                        tested += 1;
                    }
                }
                (Err(_), Err(_)) => {
                    tested += 1;
                }
                (Ok(_), Err(_)) => {
                    tested += 1;
                }
                (Err(e), Ok(_)) if known_corrupt => {
                    eprintln!(
                        "  {}: we reject, ref accepts (known corrupt): {}",
                        filename, e
                    );
                    tested += 1;
                }
                (Err(e), Ok(_)) => {
                    failures.push(alloc::format!(
                        "{}: we failed but ref succeeded: {}",
                        filename,
                        e
                    ));
                }
            }
        }

        eprintln!(
            "Regression fixtures: {} tested, {} failures",
            tested,
            failures.len()
        );
        if !failures.is_empty() {
            for f in &failures {
                eprintln!("  FAIL: {}", f);
            }
            panic!("{} regression fixture failures", failures.len());
        }
        assert!(
            tested >= 8,
            "expected at least 8 fixtures, found {}",
            tested
        );
    }

    /// Compare our decoder's pixel output against the reference png crate
    /// for every PNGSuite file, fetched via codec-corpus.
    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn pngsuite_comparison() {
        let corpus = match codec_corpus::Corpus::new() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("Skipping PNGSuite comparison: {e}");
                return;
            }
        };
        let suite_dir = match corpus.get("pngsuite") {
            Ok(p) => p,
            Err(e) => {
                eprintln!("Skipping PNGSuite comparison: {e}");
                return;
            }
        };

        let mut tested = 0;
        let mut skipped = 0;
        let mut failures = Vec::new();

        for entry in std::fs::read_dir(suite_dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("png") {
                continue;
            }

            let filename = path.file_name().unwrap().to_str().unwrap().to_string();

            // Skip files that are intentionally corrupt (start with 'x')
            if filename.starts_with('x') {
                skipped += 1;
                continue;
            }

            let data = std::fs::read(&path).unwrap();

            let our_result =
                decode_png(&data, &crate::decode::PngDecodeConfig::none(), &Unstoppable);
            let ref_result = decode_with_png_crate(&data);

            match (our_result, ref_result) {
                (Ok(ours), Ok(reference)) => {
                    let our_bytes = pixel_data_to_bytes(&ours.pixels);
                    let ref_bytes = pixel_data_to_bytes(&reference.pixels);

                    if our_bytes != ref_bytes {
                        let our_desc = format_pixel_data(&ours.pixels);
                        let ref_desc = format_pixel_data(&reference.pixels);
                        failures.push(alloc::format!(
                            "{}: pixel mismatch (ours={}, ref={}, our_len={}, ref_len={})",
                            filename,
                            our_desc,
                            ref_desc,
                            our_bytes.len(),
                            ref_bytes.len()
                        ));
                    } else {
                        tested += 1;
                    }
                }
                (Err(e), Ok(_)) => {
                    failures.push(alloc::format!(
                        "{}: we failed but ref succeeded: {}",
                        filename,
                        e
                    ));
                }
                (Ok(_), Err(_)) => {
                    tested += 1;
                }
                (Err(_), Err(_)) => {
                    skipped += 1;
                }
            }
        }

        eprintln!(
            "PNGSuite: {} matched, {} skipped, {} failures",
            tested,
            skipped,
            failures.len()
        );
        if !failures.is_empty() {
            for f in &failures {
                eprintln!("  FAIL: {}", f);
            }
            panic!(
                "{} PNGSuite comparison failures (see stderr)",
                failures.len()
            );
        }
    }

    /// Compare our decoder against the reference png crate on the
    /// png-conformance corpus.
    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn png_conformance_corpus() {
        let corpus = match codec_corpus::Corpus::new() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("Skipping png-conformance comparison: {e}");
                return;
            }
        };
        let conf_dir = match corpus.get("png-conformance") {
            Ok(p) => p,
            Err(e) => {
                eprintln!("Skipping png-conformance comparison: {e}");
                return;
            }
        };

        let mut tested = 0;
        let mut failures = Vec::new();

        for entry in std::fs::read_dir(&conf_dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("png") {
                continue;
            }

            let filename = path.file_name().unwrap().to_str().unwrap().to_string();
            let data = std::fs::read(&path).unwrap();

            let known_corrupt = filename.contains("badadler");

            let our_result =
                decode_png(&data, &crate::decode::PngDecodeConfig::none(), &Unstoppable);
            let ref_result = decode_with_png_crate(&data);

            match (our_result, ref_result) {
                (Ok(ours), Ok(reference)) => {
                    let our_bytes = pixel_data_to_bytes(&ours.pixels);
                    let ref_bytes = pixel_data_to_bytes(&reference.pixels);
                    if our_bytes != ref_bytes {
                        let our_desc = format_pixel_data(&ours.pixels);
                        let ref_desc = format_pixel_data(&reference.pixels);
                        failures.push(alloc::format!(
                            "{}: pixel mismatch (ours={}, ref={}, our_len={}, ref_len={})",
                            filename,
                            our_desc,
                            ref_desc,
                            our_bytes.len(),
                            ref_bytes.len()
                        ));
                    } else {
                        tested += 1;
                    }
                }
                (Err(_), Err(_)) => {
                    tested += 1;
                }
                (Ok(_), Err(_)) => {
                    tested += 1;
                }
                (Err(e), Ok(_)) if known_corrupt => {
                    eprintln!(
                        "  {}: we reject, ref accepts (known corrupt): {}",
                        filename, e
                    );
                    tested += 1;
                }
                (Err(e), Ok(_)) => {
                    failures.push(alloc::format!(
                        "{}: we failed but ref succeeded: {}",
                        filename,
                        e
                    ));
                }
            }
        }

        eprintln!(
            "png-conformance: {} tested, {} failures",
            tested,
            failures.len()
        );
        if !failures.is_empty() {
            for f in &failures {
                eprintln!("  FAIL: {}", f);
            }
            panic!(
                "{} png-conformance comparison failures (see stderr)",
                failures.len()
            );
        }
        assert!(
            tested >= 11,
            "expected at least 11 png-conformance files, found {}",
            tested
        );
    }

    /// Decode using the reference png crate.
    fn decode_with_png_crate(data: &[u8]) -> Result<PngDecodeOutput, String> {
        use std::io::Cursor;

        let cursor = Cursor::new(data);
        let mut decoder = png::Decoder::new(cursor);
        decoder.set_transformations(png::Transformations::EXPAND);
        let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
        let w = reader.info().width as usize;
        let h = reader.info().height as usize;
        let src_bit_depth = reader.info().bit_depth as u8;

        let (ct, bd) = reader.output_color_type();
        let buffer_size = reader.output_buffer_size().ok_or("no buffer size")?;
        let mut raw_pixels = vec![0u8; buffer_size];
        let output_info = reader
            .next_frame(&mut raw_pixels)
            .map_err(|e| e.to_string())?;
        raw_pixels.truncate(output_info.buffer_size());

        // Convert to native endian for 16-bit
        let pixels: PixelBuf = match (ct, bd) {
            (png::ColorType::Rgba, png::BitDepth::Sixteen) => {
                let native = be_to_native_16_ref(&raw_pixels);
                let rgba: &[Rgba<u16>] = bytemuck::cast_slice(&native);
                PixelBuf::from_imgvec(
                    ImgVec::new(rgba.to_vec(), w, h),
                    zenpixels::ColorSpace::SRGB_ALPHA,
                )
                .map_err(|e| e.to_string())?
            }
            (png::ColorType::Rgba, _) => {
                let rgba: &[Rgba<u8>] = bytemuck::cast_slice(&raw_pixels);
                PixelBuf::from_imgvec(
                    ImgVec::new(rgba.to_vec(), w, h),
                    zenpixels::ColorSpace::SRGB_ALPHA,
                )
                .map_err(|e| e.to_string())?
            }
            (png::ColorType::Rgb, png::BitDepth::Sixteen) => {
                let native = be_to_native_16_ref(&raw_pixels);
                let rgb: &[Rgb<u16>] = bytemuck::cast_slice(&native);
                PixelBuf::from_imgvec(ImgVec::new(rgb.to_vec(), w, h), zenpixels::ColorSpace::SRGB)
                    .map_err(|e| e.to_string())?
            }
            (png::ColorType::Rgb, _) => {
                let rgb: &[Rgb<u8>] = bytemuck::cast_slice(&raw_pixels);
                PixelBuf::from_imgvec(ImgVec::new(rgb.to_vec(), w, h), zenpixels::ColorSpace::SRGB)
                    .map_err(|e| e.to_string())?
            }
            (png::ColorType::GrayscaleAlpha, png::BitDepth::Sixteen) => {
                let native = be_to_native_16_ref(&raw_pixels);
                let ga: &[[u16; 2]] = bytemuck::cast_slice(&native);
                let pixels: Vec<GrayAlpha16> =
                    ga.iter().map(|&[v, a]| GrayAlpha16::new(v, a)).collect();
                PixelBuf::from_imgvec(
                    ImgVec::new(pixels, w, h),
                    zenpixels::ColorSpace::GRAY_SRGB.with_alpha(zenpixels::AlphaMode::Straight),
                )
                .map_err(|e| e.to_string())?
            }
            (png::ColorType::GrayscaleAlpha, _) => {
                // GA8 → RGBA8 (matches our decoder behavior)
                let rgba: Vec<Rgba<u8>> = raw_pixels
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|ga| Rgba {
                        r: ga[0],
                        g: ga[0],
                        b: ga[0],
                        a: ga[1],
                    })
                    .collect();
                PixelBuf::from_imgvec(ImgVec::new(rgba, w, h), zenpixels::ColorSpace::SRGB_ALPHA)
                    .map_err(|e| e.to_string())?
            }
            (png::ColorType::Grayscale, png::BitDepth::Sixteen) => {
                let native = be_to_native_16_ref(&raw_pixels);
                let gray: &[Gray<u16>] = bytemuck::cast_slice(&native);
                PixelBuf::from_imgvec(
                    ImgVec::new(gray.to_vec(), w, h),
                    zenpixels::ColorSpace::GRAY_SRGB,
                )
                .map_err(|e| e.to_string())?
            }
            (png::ColorType::Grayscale, _) => {
                let gray: Vec<Gray<u8>> = raw_pixels.iter().map(|&g| Gray(g)).collect();
                PixelBuf::from_imgvec(ImgVec::new(gray, w, h), zenpixels::ColorSpace::GRAY_SRGB)
                    .map_err(|e| e.to_string())?
            }
            (png::ColorType::Indexed, _) => {
                return Err("indexed not expanded".into());
            }
        };

        let src_color_type = match reader.info().color_type {
            png::ColorType::Grayscale => 0,
            png::ColorType::Rgb => 2,
            png::ColorType::Indexed => 3,
            png::ColorType::GrayscaleAlpha => 4,
            png::ColorType::Rgba => 6,
        };
        let info = PngInfo {
            width: w as u32,
            height: h as u32,
            has_alpha: false,
            sequence: zencodec::ImageSequence::Single,
            bit_depth: src_bit_depth,
            color_type: src_color_type,
            icc_profile: None,
            exif: None,
            xmp: None,
            source_gamma: None,
            srgb_intent: None,
            chromaticities: None,
            cicp: None,
            content_light_level: None,
            content_light_level_raw: None,
            mastering_display: None,
            mastering_display_raw: None,
            pixels_per_unit_x: None,
            pixels_per_unit_y: None,
            phys_unit: None,
            text_chunks: Vec::new(),
            background: None,
            last_modified: None,
            significant_bits: None,
            interlaced: reader.info().interlaced,
            palette_size: None,
            compressed_data_size: 0,
            creating_tool: None,
            unknown_chunks: Vec::new(),
        };

        Ok(PngDecodeOutput {
            pixels,
            info,
            warnings: Vec::new(),
        })
    }

    fn be_to_native_16_ref(bytes: &[u8]) -> Vec<u16> {
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect()
    }

    fn pixel_data_to_bytes(pixels: &PixelBuf) -> Vec<u8> {
        pixels.as_view().to_contiguous_bytes().unwrap().into_owned()
    }

    fn format_pixel_data(pixels: &PixelBuf) -> &'static str {
        let desc = pixels.format();
        match (desc.layout().order(), desc.layout().sample()) {
            (ChannelOrder::Rgb, SampleType::U8) => "Rgb8",
            (ChannelOrder::Rgba, SampleType::U8) => "Rgba8",
            (ChannelOrder::Gray, SampleType::U8) => "Gray8",
            (ChannelOrder::Rgb, SampleType::U16) => "Rgb16",
            (ChannelOrder::Rgba, SampleType::U16) => "Rgba16",
            (ChannelOrder::Gray, SampleType::U16) => "Gray16",
            (ChannelOrder::GrayAlpha, SampleType::U16) => "GrayAlpha16",
            _ => "Other",
        }
    }

    /// Walk a directory tree collecting all .png files.
    fn collect_pngs(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut pngs = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&d) else {
                continue;
            };
            for entry in entries {
                let Ok(entry) = entry else { continue };
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().and_then(|e| e.to_str()) == Some("png") {
                    pngs.push(path);
                }
            }
        }
        pngs.sort();
        pngs
    }

    /// Mass-test our decoder against the png crate on all PNG corpuses.
    #[test]
    fn corpus_comparison_vs_png_crate() {
        let codec_corpus = std::env::var("CODEC_CORPUS_DIR")
            .unwrap_or_else(|_| "/home/lilith/work/codec-corpus".to_string());
        let discover =
            std::env::var("DISCOVER_DIR").unwrap_or_else(|_| "/mnt/v/discover".to_string());
        let jpeg_encoder = std::env::var("JPEG_ENCODER_DIR")
            .unwrap_or_else(|_| "/home/lilith/work/jpeg-encoder".to_string());
        let corpus_dirs: Vec<(&str, String)> = vec![
            ("codec-corpus", codec_corpus),
            ("discover", format!("{discover}/images")),
            ("kodak", format!("{discover}/kodak/images")),
            ("image-png", format!("{jpeg_encoder}/external/image-png")),
        ];

        let mut total_tested = 0u32;
        let mut total_skipped = 0u32;
        let mut total_both_err = 0u32;
        let mut failures: Vec<String> = Vec::new();

        for (corpus_name, dir) in &corpus_dirs {
            let dir_path = std::path::Path::new(dir);
            if !dir_path.exists() {
                eprintln!("Corpus '{}' not found at {}, skipping", corpus_name, dir);
                continue;
            }

            let pngs = collect_pngs(dir_path);
            eprintln!("Corpus '{}': {} PNG files found", corpus_name, pngs.len());

            let mut corpus_tested = 0u32;
            let mut corpus_skipped = 0u32;
            let mut corpus_both_err = 0u32;

            let progress_interval = if pngs.len() > 1000 {
                pngs.len() / 20
            } else {
                usize::MAX
            };

            for (idx, path) in pngs.iter().enumerate() {
                if idx > 0 && idx % progress_interval == 0 {
                    eprintln!(
                        "  [{}/{}] {} matched, {} failures so far",
                        idx,
                        pngs.len(),
                        corpus_tested,
                        failures.len()
                    );
                }

                let filename = path.strip_prefix(dir_path).unwrap_or(path);
                let filename_str = filename.display().to_string();

                // Skip intentionally corrupt files
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                    && ((stem.starts_with('x') && filename_str.contains("pngsuite"))
                        || stem == "badadler")
                {
                    corpus_skipped += 1;
                    continue;
                }

                let data = match std::fs::read(path) {
                    Ok(d) => d,
                    Err(e) => {
                        eprintln!("  read error {}: {}", filename_str, e);
                        corpus_skipped += 1;
                        continue;
                    }
                };

                let our_result =
                    decode_png(&data, &crate::decode::PngDecodeConfig::none(), &Unstoppable);
                let ref_result = decode_with_png_crate(&data);

                match (our_result, ref_result) {
                    (Ok(ours), Ok(reference)) => {
                        let our_bytes = pixel_data_to_bytes(&ours.pixels);
                        let ref_bytes = pixel_data_to_bytes(&reference.pixels);

                        if our_bytes != ref_bytes {
                            let our_desc = format_pixel_data(&ours.pixels);
                            let ref_desc = format_pixel_data(&reference.pixels);
                            failures.push(alloc::format!(
                                "[{}] {}: pixel mismatch (ours={}, ref={}, our_len={}, ref_len={})",
                                corpus_name,
                                filename_str,
                                our_desc,
                                ref_desc,
                                our_bytes.len(),
                                ref_bytes.len()
                            ));
                        } else {
                            corpus_tested += 1;
                        }
                    }
                    (Err(e), Ok(_)) => {
                        failures.push(alloc::format!(
                            "[{}] {}: we failed but ref succeeded: {}",
                            corpus_name,
                            filename_str,
                            e
                        ));
                    }
                    (Ok(_), Err(_)) => {
                        corpus_tested += 1;
                    }
                    (Err(_), Err(_)) => {
                        corpus_both_err += 1;
                    }
                }
            }

            eprintln!(
                "  {} matched, {} skipped, {} both-err, {} failures so far",
                corpus_tested,
                corpus_skipped,
                corpus_both_err,
                failures.len()
            );
            total_tested += corpus_tested;
            total_skipped += corpus_skipped;
            total_both_err += corpus_both_err;
        }

        eprintln!(
            "\n=== TOTAL: {} matched, {} skipped, {} both-err, {} failures ===",
            total_tested,
            total_skipped,
            total_both_err,
            failures.len()
        );

        if !failures.is_empty() {
            eprintln!("\nFailures:");
            for f in &failures {
                eprintln!("  FAIL: {}", f);
            }
            panic!("{} corpus comparison failures (see stderr)", failures.len());
        }
    }

    /// Mass-test against corpus-builder scraped PNGs (85K+ files).
    /// Run with: cargo test --release corpus_builder -- --nocapture --ignored
    #[test]
    #[ignore]
    fn corpus_builder_comparison() {
        use std::io::Write;

        let cb_base = std::env::var("CORPUS_BUILDER_OUTPUT_DIR")
            .unwrap_or_else(|_| "/mnt/v/output/corpus-builder".to_string());
        let corpus_dirs: Vec<(&str, String)> = vec![
            ("png-8", format!("{cb_base}/png-8")),
            ("png-24-32", format!("{cb_base}/png-24-32")),
            ("apng", format!("{cb_base}/apng")),
            ("repro", format!("{cb_base}/repro-images")),
        ];

        let results_base = std::env::var("ZENPNG_OUTPUT_DIR")
            .unwrap_or_else(|_| "/mnt/v/output/zenpng".to_string());
        let results_dir = std::path::PathBuf::from(&results_base);
        std::fs::create_dir_all(&results_dir).unwrap();
        let results_path = results_dir.join("corpus_results.jsonl");

        // Load already-tested paths for resumption
        let mut done: std::collections::HashSet<String> = std::collections::HashSet::new();
        if results_path.exists()
            && let Ok(contents) = std::fs::read_to_string(&results_path)
        {
            for line in contents.lines() {
                if let Some(path_start) = line.find("\"path\":\"") {
                    let rest = &line[path_start + 8..];
                    if let Some(end) = rest.find('"') {
                        done.insert(rest[..end].to_string());
                    }
                }
            }
        }
        eprintln!("Loaded {} already-tested results", done.len());

        let mut results_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&results_path)
            .unwrap();

        let mut total_tested = 0u32;
        let mut total_we_fail = 0u32;
        let mut total_both_err = 0u32;
        let mut total_pixel_mismatch = 0u32;
        let mut total_skipped = 0u32;
        let mut total_timeout = 0u32;

        let timeout_dur = std::time::Duration::from_secs(30);

        for (corpus_name, dir) in &corpus_dirs {
            let dir_path = std::path::Path::new(dir);
            if !dir_path.exists() {
                eprintln!("Corpus '{}' not found at {}, skipping", corpus_name, dir);
                continue;
            }

            let pngs = collect_pngs(dir_path);
            eprintln!("Corpus '{}': {} PNG files found", corpus_name, pngs.len());

            let mut corpus_tested = 0u32;
            let mut corpus_we_fail = 0u32;
            let mut corpus_both_err = 0u32;
            let progress_interval = if pngs.len() > 500 {
                pngs.len() / 20
            } else {
                usize::MAX
            };

            for (idx, path) in pngs.iter().enumerate() {
                if idx > 0 && idx % progress_interval == 0 {
                    eprintln!(
                        "  [{}/{}] {} ok, {} we-fail, {} mismatch, {} timeout",
                        idx,
                        pngs.len(),
                        corpus_tested,
                        corpus_we_fail,
                        total_pixel_mismatch,
                        total_timeout
                    );
                }

                let path_str = path.display().to_string();

                // Skip already-tested files
                if done.contains(&path_str) {
                    total_skipped += 1;
                    continue;
                }

                let data = match std::fs::read(path) {
                    Ok(d) => d,
                    Err(_) => continue,
                };

                // Skip very large files (>50MB)
                if data.len() > 50_000_000 {
                    let _ = writeln!(
                        results_file,
                        "{{\"path\":\"{}\",\"corpus\":\"{}\",\"result\":\"skipped\",\"reason\":\"too_large\",\"size\":{}}}",
                        path_str,
                        corpus_name,
                        data.len()
                    );
                    corpus_we_fail += 1;
                    continue;
                }

                // Decode with hard thread-based timeout
                let data_clone = data.clone();
                let handle = std::thread::spawn(move || {
                    decode_png(
                        &data_clone,
                        &crate::decode::PngDecodeConfig::none(),
                        &Unstoppable,
                    )
                });
                let deadline = std::time::Instant::now() + timeout_dur;
                let our_result = loop {
                    if handle.is_finished() {
                        break handle.join().unwrap();
                    }
                    if std::time::Instant::now() >= deadline {
                        let _ = writeln!(
                            results_file,
                            "{{\"path\":\"{}\",\"corpus\":\"{}\",\"result\":\"timeout\",\"size\":{}}}",
                            path_str,
                            corpus_name,
                            data.len()
                        );
                        total_timeout += 1;
                        corpus_we_fail += 1;
                        break Err(PngError::Decode("timeout".into()).into());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                };
                if our_result
                    .as_ref()
                    .is_err_and(|e| alloc::format!("{e}").contains("timeout"))
                {
                    continue;
                }

                let ref_result = decode_with_png_crate(&data);

                let result_str = match (&our_result, &ref_result) {
                    (Ok(ours), Ok(reference)) => {
                        let our_bytes = pixel_data_to_bytes(&ours.pixels);
                        let ref_bytes = pixel_data_to_bytes(&reference.pixels);

                        if our_bytes != ref_bytes {
                            total_pixel_mismatch += 1;
                            alloc::format!(
                                "{{\"path\":\"{}\",\"corpus\":\"{}\",\"result\":\"pixel_mismatch\",\"ours\":\"{}\",\"ref\":\"{}\",\"our_len\":{},\"ref_len\":{}}}",
                                path_str,
                                corpus_name,
                                format_pixel_data(&ours.pixels),
                                format_pixel_data(&reference.pixels),
                                our_bytes.len(),
                                ref_bytes.len()
                            )
                        } else {
                            corpus_tested += 1;
                            alloc::format!(
                                "{{\"path\":\"{}\",\"corpus\":\"{}\",\"result\":\"ok\"}}",
                                path_str,
                                corpus_name
                            )
                        }
                    }
                    (Err(e), Ok(_)) => {
                        corpus_we_fail += 1;
                        let err_msg = alloc::format!("{}", e).replace('"', "'");
                        alloc::format!(
                            "{{\"path\":\"{}\",\"corpus\":\"{}\",\"result\":\"we_fail\",\"error\":\"{}\"}}",
                            path_str,
                            corpus_name,
                            err_msg
                        )
                    }
                    (Ok(_), Err(_)) => {
                        corpus_tested += 1;
                        alloc::format!(
                            "{{\"path\":\"{}\",\"corpus\":\"{}\",\"result\":\"ok_ref_fail\"}}",
                            path_str,
                            corpus_name
                        )
                    }
                    (Err(_), Err(_)) => {
                        corpus_both_err += 1;
                        alloc::format!(
                            "{{\"path\":\"{}\",\"corpus\":\"{}\",\"result\":\"both_fail\"}}",
                            path_str,
                            corpus_name
                        )
                    }
                };

                let _ = writeln!(results_file, "{}", result_str);
            }

            eprintln!(
                "  {} ok, {} we-fail, {} both-err",
                corpus_tested, corpus_we_fail, corpus_both_err
            );
            total_tested += corpus_tested;
            total_we_fail += corpus_we_fail;
            total_both_err += corpus_both_err;
        }

        drop(results_file);

        eprintln!(
            "\n=== TOTAL: {} ok, {} we-fail, {} both-err, {} pixel-mismatch, {} timeout, {} skipped(resumed) ===",
            total_tested,
            total_we_fail,
            total_both_err,
            total_pixel_mismatch,
            total_timeout,
            total_skipped
        );
        eprintln!("Results written to {}", results_path.display());

        if total_pixel_mismatch > 0 {
            panic!(
                "{} pixel mismatches (see {})",
                total_pixel_mismatch,
                results_path.display()
            );
        }
    }

    /// Targeted test: compare zenflate batch vs streaming decompressor.
    #[test]
    #[ignore]
    fn streaming_vs_batch_decompressor() {
        use enough::Unstoppable;

        let cb = std::env::var("CORPUS_BUILDER_OUTPUT_DIR")
            .unwrap_or_else(|_| "/mnt/v/output/corpus-builder".to_string());
        let test_files = [
            format!("{cb}/png-8/g8_dff1977698eea27b.png"),
            format!("{cb}/png-8/g8_f977635ec6266135.png"),
            format!("{cb}/png-8/google_hudsonvalleyseed_com_56490ab04e5742ee.png"),
        ];

        for path in &test_files {
            let data = match std::fs::read(path) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("Skipping {}: {}", path, e);
                    continue;
                }
            };

            // Extract IHDR and concatenated IDAT data
            let mut pos = 8usize;
            let mut idat_data = Vec::new();
            let mut ihdr_data = None;
            while pos + 12 <= data.len() {
                let length = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
                let chunk_type: [u8; 4] = data[pos + 4..pos + 8].try_into().unwrap();
                let data_start = pos + 8;
                let Some(data_end) = data_start.checked_add(length) else {
                    break;
                };
                let Some(crc_end) = data_end.checked_add(4) else {
                    break;
                };
                if crc_end > data.len() {
                    break;
                }
                if &chunk_type == b"IHDR" {
                    ihdr_data = Some(data[data_start..data_end].to_vec());
                } else if &chunk_type == b"IDAT" {
                    idat_data.extend_from_slice(&data[data_start..data_end]);
                } else if &chunk_type == b"IEND" {
                    break;
                }
                pos = crc_end;
            }

            let ihdr = ihdr_data.unwrap();
            let w = u32::from_be_bytes(ihdr[0..4].try_into().unwrap());
            let h = u32::from_be_bytes(ihdr[4..8].try_into().unwrap());
            let depth = ihdr[8];
            let ctype = ihdr[9];
            let channels: usize = match ctype {
                0 => 1,
                2 => 3,
                3 => 1,
                4 => 2,
                6 => 4,
                _ => panic!("unknown color type"),
            };
            let stride = 1 + w as usize * channels * (depth as usize / 8).max(1);
            let expected_size = stride * h as usize;

            eprintln!(
                "\n{}: {}x{} depth={} ctype={}, IDAT={} bytes, expected decompressed={}",
                path,
                w,
                h,
                depth,
                ctype,
                idat_data.len(),
                expected_size
            );

            // Test 1: Batch decompressor (whole-buffer)
            let mut output = vec![0u8; expected_size + 65536]; // extra space
            let mut batch = zenflate::Decompressor::new();
            let batch_result = batch.zlib_decompress(&idat_data, &mut output, Unstoppable);
            match &batch_result {
                Ok(outcome) => eprintln!("  Batch: OK, {} bytes output", outcome.output_written),
                Err(e) => eprintln!("  Batch: FAILED: {:?}", e),
            }

            // Test 2: Streaming decompressor
            struct SliceSource<'a> {
                data: &'a [u8],
                pos: usize,
            }
            impl zenflate::InputSource for SliceSource<'_> {
                type Error = std::io::Error;
                fn fill_buf(&mut self) -> Result<&[u8], Self::Error> {
                    Ok(&self.data[self.pos..])
                }
                fn consume(&mut self, amt: usize) {
                    self.pos += amt;
                }
            }

            let source = SliceSource {
                data: &idat_data,
                pos: 0,
            };
            let mut stream = zenflate::StreamDecompressor::zlib(source, stride * 2);
            let mut total_output = 0usize;
            let mut stream_err = None;
            loop {
                if stream.is_done() {
                    break;
                }
                match stream.fill() {
                    Ok(_) => {}
                    Err(e) => {
                        stream_err = Some(alloc::format!("{:?}", e));
                        break;
                    }
                }
                let peeked = stream.peek().len();
                total_output += peeked;
                stream.advance(peeked);
            }
            match &stream_err {
                None => eprintln!("  Stream(zlib): OK, {} bytes output", total_output),
                Some(e) => eprintln!("  Stream(zlib): FAILED at {} bytes: {}", total_output, e),
            }

            // Test 2b: Raw deflate streaming (skip zlib header 2 bytes, footer 4 bytes)
            let raw_deflate = &idat_data[2..idat_data.len() - 4];
            let source = SliceSource {
                data: raw_deflate,
                pos: 0,
            };
            let mut stream = zenflate::StreamDecompressor::deflate(source, stride * 2);
            let mut total_output = 0usize;
            let mut stream_err = None;
            loop {
                if stream.is_done() {
                    break;
                }
                match stream.fill() {
                    Ok(_) => {}
                    Err(e) => {
                        stream_err = Some(alloc::format!("{:?}", e));
                        break;
                    }
                }
                let peeked = stream.peek().len();
                total_output += peeked;
                stream.advance(peeked);
            }
            match &stream_err {
                None => eprintln!("  Stream(raw): OK, {} bytes output", total_output),
                Some(e) => eprintln!("  Stream(raw): FAILED at {} bytes: {}", total_output, e),
            }

            // Test 3: Streaming with small chunk source (simulates IDAT chunks)
            struct ChunkedSource<'a> {
                data: &'a [u8],
                pos: usize,
                chunk_size: usize,
            }
            impl zenflate::InputSource for ChunkedSource<'_> {
                type Error = std::io::Error;
                fn fill_buf(&mut self) -> Result<&[u8], Self::Error> {
                    let end = (self.pos + self.chunk_size).min(self.data.len());
                    Ok(&self.data[self.pos..end])
                }
                fn consume(&mut self, amt: usize) {
                    self.pos += amt;
                }
            }

            for chunk_size in [256, 512, 1024, 4096, 8192] {
                let source = ChunkedSource {
                    data: &idat_data,
                    pos: 0,
                    chunk_size,
                };
                let mut stream = zenflate::StreamDecompressor::zlib(source, stride * 2);
                let mut total = 0usize;
                let mut err = None;
                loop {
                    if stream.is_done() {
                        break;
                    }
                    match stream.fill() {
                        Ok(_) => {}
                        Err(e) => {
                            err = Some(alloc::format!("{:?}", e));
                            break;
                        }
                    }
                    let p = stream.peek().len();
                    total += p;
                    stream.advance(p);
                }
                match &err {
                    None => eprintln!("  Stream(chunk={}): OK, {} bytes", chunk_size, total),
                    Some(e) => eprintln!(
                        "  Stream(chunk={}): FAILED at {} bytes: {}",
                        chunk_size, total, e
                    ),
                }
            }

            // Verify batch succeeded
            assert!(
                batch_result.is_ok(),
                "Batch decompressor should succeed on {}",
                path
            );
        }
    }

    /// Compare pixel output for a specific file that showed a pixel mismatch.
    #[test]
    #[ignore]
    fn debug_pixel_mismatch() {
        let cb = std::env::var("CORPUS_BUILDER_OUTPUT_DIR")
            .unwrap_or_else(|_| "/mnt/v/output/corpus-builder".to_string());
        let path = format!(
            "{cb}/repro-images/image-rs_image-png/346/177061203-3c6b1002-fb61-4f86-97f6-f0470cb03d84.png"
        );
        let data = match std::fs::read(&path) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("Skipping: {}", e);
                return;
            }
        };

        let our = decode_png(
            &data,
            &crate::decode::PngDecodeConfig::none(),
            &enough::Unstoppable,
        )
        .unwrap();
        let our_bytes = pixel_data_to_bytes(&our.pixels);
        eprintln!(
            "Our format: {}, {} bytes",
            format_pixel_data(&our.pixels),
            our_bytes.len()
        );
        eprintln!(
            "Our first 32 bytes: {:?}",
            &our_bytes[..32.min(our_bytes.len())]
        );

        let reference = decode_with_png_crate(&data).unwrap();
        let ref_bytes = pixel_data_to_bytes(&reference.pixels);
        eprintln!(
            "Ref format: {}, {} bytes",
            format_pixel_data(&reference.pixels),
            ref_bytes.len()
        );
        eprintln!(
            "Ref first 32 bytes: {:?}",
            &ref_bytes[..32.min(ref_bytes.len())]
        );

        let mut diffs = 0;
        for (i, (a, b)) in our_bytes.iter().zip(ref_bytes.iter()).enumerate() {
            if a != b {
                if diffs < 20 {
                    let px = i / 4;
                    let ch = ["R", "G", "B", "A"][i % 4];
                    eprintln!(
                        "  diff byte {}: pixel {} {}: ours={} ref={}",
                        i, px, ch, a, b
                    );
                }
                diffs += 1;
            }
        }
        eprintln!("Total diffs: {} of {} bytes", diffs, our_bytes.len());
        assert_eq!(diffs, 0, "Pixel data should match");
    }

    /// Compare streaming vs batch decompressor output byte-by-byte.
    #[test]
    #[ignore]
    fn debug_streaming_divergence() {
        let cb = std::env::var("CORPUS_BUILDER_OUTPUT_DIR")
            .unwrap_or_else(|_| "/mnt/v/output/corpus-builder".to_string());
        let path = format!("{cb}/png-8/wm_upload_wikimedia_org_13efdd48e85b970e.png");
        let data = match std::fs::read(&path) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("Skipping: {}", e);
                return;
            }
        };

        // Extract IDAT data
        let mut pos = 8usize;
        let mut idat_data = Vec::new();
        while pos + 12 <= data.len() {
            let length = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
            let chunk_type: [u8; 4] = data[pos + 4..pos + 8].try_into().unwrap();
            let data_start = pos + 8;
            let Some(data_end) = data_start.checked_add(length) else {
                break;
            };
            let Some(crc_end) = data_end.checked_add(4) else {
                break;
            };
            if crc_end > data.len() {
                break;
            }
            if &chunk_type == b"IDAT" {
                idat_data.extend_from_slice(&data[data_start..data_end]);
            } else if &chunk_type == b"IEND" {
                break;
            }
            pos = crc_end;
        }
        eprintln!("IDAT: {} bytes compressed", idat_data.len());

        // Batch decompress (reference)
        let mut batch_output = vec![0u8; 128 * 1024 * 1024];
        let mut batch = zenflate::Decompressor::new();
        let batch_result =
            batch.zlib_decompress(&idat_data, &mut batch_output, enough::Unstoppable);
        let batch_len = match &batch_result {
            Ok(outcome) => {
                eprintln!("Batch: OK, {} bytes", outcome.output_written);
                outcome.output_written
            }
            Err(e) => {
                eprintln!("Batch: FAILED {:?}", e);
                let last_nonzero = batch_output.iter().rposition(|&b| b != 0).unwrap_or(0);
                eprintln!("  Batch wrote up to ~{} bytes before failure", last_nonzero);
                last_nonzero + 1
            }
        };

        // Streaming decompress
        struct SliceSource<'a> {
            data: &'a [u8],
            pos: usize,
        }
        impl zenflate::InputSource for SliceSource<'_> {
            type Error = std::io::Error;
            fn fill_buf(&mut self) -> Result<&[u8], Self::Error> {
                Ok(&self.data[self.pos..])
            }
            fn consume(&mut self, amt: usize) {
                self.pos += amt;
            }
        }

        let source = SliceSource {
            data: &idat_data,
            pos: 0,
        };
        let mut stream = zenflate::StreamDecompressor::zlib(source, 65536);
        let mut stream_output = Vec::with_capacity(batch_len);
        let mut stream_err = None;
        loop {
            if stream.is_done() {
                break;
            }
            match stream.fill() {
                Ok(_) => {}
                Err(e) => {
                    stream_err = Some(alloc::format!("{:?}", e));
                    break;
                }
            }
            let peeked = stream.peek();
            stream_output.extend_from_slice(peeked);
            stream.advance(peeked.len());
        }
        eprintln!(
            "Stream: {} bytes, err={:?}",
            stream_output.len(),
            stream_err
        );

        // Compare byte-by-byte
        let cmp_len = batch_len.min(stream_output.len());
        let mut first_diff = None;
        for i in 0..cmp_len {
            if batch_output[i] != stream_output[i] {
                first_diff = Some(i);
                break;
            }
        }

        if let Some(diff_pos) = first_diff {
            eprintln!("\nFIRST DIVERGENCE at byte {}", diff_pos);
            eprintln!(
                "  batch[{}..]: {:?}",
                diff_pos,
                &batch_output[diff_pos..diff_pos + 20.min(batch_len - diff_pos)]
            );
            eprintln!(
                "  stream[{}..]: {:?}",
                diff_pos,
                &stream_output[diff_pos..diff_pos + 20.min(stream_output.len() - diff_pos)]
            );
            let stride = 12316;
            let row = diff_pos / stride;
            let col = diff_pos % stride;
            eprintln!("  Row {}, col {} (stride={})", row, col, stride);
        } else if batch_len != stream_output.len() {
            eprintln!(
                "Same up to {} bytes, but lengths differ: batch={} stream={}",
                cmp_len,
                batch_len,
                stream_output.len()
            );
        } else {
            eprintln!("IDENTICAL: {} bytes match perfectly", batch_len);
        }
    }

    /// Test all previously-failing corpus files after fastloop refill fix.
    #[test]
    #[ignore]
    fn debug_remaining_we_fail() {
        let cb = std::env::var("CORPUS_BUILDER_OUTPUT_DIR")
            .unwrap_or_else(|_| "/mnt/v/output/corpus-builder".to_string());
        let files = [
            format!("{cb}/png-8/wm_upload_wikimedia_org_13efdd48e85b970e.png"),
            format!("{cb}/png-24-32/wm_upload_wikimedia_org_45634e241d7821a3.png"),
            format!("{cb}/png-24-32/wm_upload_wikimedia_org_72ec2889934b6b15.png"),
            format!("{cb}/png-24-32/wm_upload_wikimedia_org_a119af42024ad225.png"),
            format!("{cb}/png-24-32/wm_upload_wikimedia_org_a23d1e831e128dff.png"),
            format!("{cb}/png-24-32/wm_upload_wikimedia_org_c8a458b0cef3d942.png"),
            format!(
                "{cb}/repro-images/libvips_libvips/1567/76076711-703ab580-5fb0-11ea-8562-27cd30e8e653.png"
            ),
            format!(
                "{cb}/repro-images/libvips_libvips/3123/199550258-f3b4ad36-10f2-47d8-af1f-9972b62b99be.png"
            ),
            format!(
                "{cb}/repro-images/libvips_libvips/3144/200133882-34bc8d61-4dbd-42de-a88a-0eaa1dae99ac.png"
            ),
        ];
        let mut failures = Vec::new();
        for path in &files {
            let name = path.rsplit('/').next().unwrap();
            let data = match std::fs::read(path) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("{name}: SKIP ({e})");
                    continue;
                }
            };
            let our = decode_png(
                &data,
                &crate::decode::PngDecodeConfig::none(),
                &enough::Unstoppable,
            );
            let reference = decode_with_png_crate(&data);
            match (&our, &reference) {
                (Ok(o), Ok(r)) => {
                    let ob = pixel_data_to_bytes(&o.pixels);
                    let rb = pixel_data_to_bytes(&r.pixels);
                    if ob == rb {
                        eprintln!("{name}: OK ({} bytes)", ob.len());
                    } else {
                        eprintln!(
                            "{name}: PIXEL MISMATCH (ours={} ref={})",
                            ob.len(),
                            rb.len()
                        );
                        failures.push(name);
                    }
                }
                (Err(e), Ok(_)) => {
                    eprintln!("{name}: WE FAIL: {e}");
                    failures.push(name);
                }
                (Ok(_), Err(e)) => {
                    eprintln!("{name}: THEY FAIL: {e}");
                }
                (Err(e1), Err(e2)) => {
                    eprintln!("{name}: BOTH FAIL: us={e1} them={e2}");
                }
            }
        }
        assert!(failures.is_empty(), "Failures: {failures:?}");
    }

    /// Craft a minimal valid 1×1 RGBA8 PNG and return its bytes.
    #[test]
    fn raw_hdr_mastering_payload_is_exact() {
        let source = craft_valid_1x1_png();
        let mut raw = [0u8; 24];
        for (slot, value) in [32000u16, 16500, 15000, 30000, 7500, 3000, 15635, 16450]
            .iter()
            .enumerate()
        {
            raw[slot * 2..slot * 2 + 2].copy_from_slice(&value.to_be_bytes());
        }
        raw[16..20].copy_from_slice(&(u32::MAX - 17).to_be_bytes());
        raw[20..24].copy_from_slice(&123u32.to_be_bytes());
        // Fixture starts with the signature and the 25-byte IHDR chunk.
        let mut png = source[..33].to_vec();
        crate::chunk::write::write_chunk(&mut png, b"cICP", &[9, 16, 0, 1]);
        crate::chunk::write::write_chunk(&mut png, b"mDCV", &raw);
        png.extend_from_slice(&source[33..]);
        assert_eq!(crate::probe(&png).unwrap().mastering_display_raw, Some(raw));
        assert_eq!(
            crate::decode(&png, &crate::PngDecodeConfig::strict(), None)
                .unwrap()
                .info
                .mastering_display_raw,
            Some(raw)
        );
        let oracle = png::Decoder::new(std::io::Cursor::new(&png))
            .read_info()
            .unwrap();
        let volume = oracle
            .info()
            .mastering_display_color_volume
            .as_ref()
            .unwrap();
        assert_eq!(volume.max_luminance, u32::MAX - 17);
        assert_eq!(volume.min_luminance, 123);
    }

    fn craft_valid_1x1_png() -> Vec<u8> {
        let img = imgref::ImgVec::new(
            vec![rgb::Rgba::<u8> {
                r: 255,
                g: 0,
                b: 0,
                a: 255,
            }],
            1,
            1,
        );
        crate::encode::encode_rgba8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            None,
            &crate::encode::EncodeConfig::default(),
            None,
        )
        .unwrap()
    }

    /// Corrupt a specific chunk's CRC in a PNG file.
    fn corrupt_chunk_crc(png: &[u8], target_type: &[u8; 4]) -> Vec<u8> {
        let mut result = png.to_vec();
        let mut pos = 8; // skip signature
        while pos + 12 <= result.len() {
            let length = u32::from_be_bytes(result[pos..pos + 4].try_into().unwrap()) as usize;
            let chunk_type: [u8; 4] = result[pos + 4..pos + 8].try_into().unwrap();
            let Some(crc_start) = (pos + 8).checked_add(length) else {
                break;
            };
            let Some(crc_end) = crc_start.checked_add(4) else {
                break;
            };
            if crc_end > result.len() {
                break;
            }
            if &chunk_type == target_type {
                // Flip a bit in the CRC
                result[crc_start] ^= 0x01;
                return result;
            }
            pos = crc_end;
        }
        panic!(
            "chunk type {:?} not found",
            core::str::from_utf8(target_type)
        );
    }

    /// Corrupt the zlib Adler-32 checksum inside IDAT data.
    fn corrupt_idat_adler(png: &[u8]) -> Vec<u8> {
        let mut result = png.to_vec();
        let mut last_idat_data_end = None;
        let mut pos = 8;
        while pos + 12 <= result.len() {
            let length = u32::from_be_bytes(result[pos..pos + 4].try_into().unwrap()) as usize;
            let chunk_type: [u8; 4] = result[pos + 4..pos + 8].try_into().unwrap();
            let data_start = pos + 8;
            let Some(data_end) = data_start.checked_add(length) else {
                break;
            };
            let Some(crc_end) = data_end.checked_add(4) else {
                break;
            };
            if crc_end > result.len() {
                break;
            }
            if chunk_type == *b"IDAT" && length > 0 {
                last_idat_data_end = Some(data_end);
            }
            pos = crc_end;
        }
        let data_end = last_idat_data_end.expect("no IDAT with data");
        result[data_end - 1] ^= 0x01;
        // Re-compute the IDAT chunk's CRC
        pos = 8;
        while pos + 12 <= result.len() {
            let length = u32::from_be_bytes(result[pos..pos + 4].try_into().unwrap()) as usize;
            let chunk_type: [u8; 4] = result[pos + 4..pos + 8].try_into().unwrap();
            let data_start = pos + 8;
            let Some(data_end_chunk) = data_start.checked_add(length) else {
                break;
            };
            let crc_start = data_end_chunk;
            let Some(crc_end) = crc_start.checked_add(4) else {
                break;
            };
            if crc_end > result.len() {
                break;
            }
            if chunk_type == *b"IDAT" && data_end_chunk == data_end {
                let crc = zenflate::crc32(
                    zenflate::crc32(0, &chunk_type),
                    &result[data_start..data_end_chunk],
                );
                result[crc_start..crc_end].copy_from_slice(&crc.to_be_bytes());
                break;
            }
            pos = crc_end;
        }
        result
    }

    #[test]
    fn corrupt_ihdr_crc_rejected_with_strict() {
        let png = craft_valid_1x1_png();
        let corrupt = corrupt_chunk_crc(&png, b"IHDR");
        let result = decode_png(
            &corrupt,
            &crate::decode::PngDecodeConfig::strict(),
            &Unstoppable,
        );
        assert!(result.is_err(), "corrupt IHDR CRC should be rejected");
        let err_msg = format!("{:?}", result.unwrap_err());
        assert!(err_msg.contains("CRC mismatch"), "error: {err_msg}");
    }

    #[test]
    fn corrupt_ihdr_crc_accepted_by_default() {
        let png = craft_valid_1x1_png();
        let corrupt = corrupt_chunk_crc(&png, b"IHDR");
        let result = decode_png(
            &corrupt,
            &crate::decode::PngDecodeConfig::none(),
            &Unstoppable,
        );
        assert!(
            result.is_ok(),
            "corrupt IHDR CRC should be accepted by default: {:?}",
            result.err()
        );
    }

    #[test]
    fn corrupt_idat_crc_rejected_with_strict() {
        let png = craft_valid_1x1_png();
        let corrupt = corrupt_chunk_crc(&png, b"IDAT");
        let result = decode_png(
            &corrupt,
            &crate::decode::PngDecodeConfig::strict(),
            &Unstoppable,
        );
        assert!(result.is_err(), "corrupt IDAT CRC should be rejected");
    }

    #[test]
    fn corrupt_idat_crc_accepted_by_default() {
        let png = craft_valid_1x1_png();
        let corrupt = corrupt_chunk_crc(&png, b"IDAT");
        let result = decode_png(
            &corrupt,
            &crate::decode::PngDecodeConfig::none(),
            &Unstoppable,
        );
        assert!(
            result.is_ok(),
            "corrupt IDAT CRC should be accepted by default: {:?}",
            result.err()
        );
    }

    #[test]
    fn corrupt_adler32_rejected_with_strict() {
        let png = craft_valid_1x1_png();
        let corrupt = corrupt_idat_adler(&png);
        let result = decode_png(
            &corrupt,
            &crate::decode::PngDecodeConfig::strict(),
            &Unstoppable,
        );
        assert!(
            result.is_err(),
            "corrupt Adler-32 should be rejected with strict"
        );
    }

    #[test]
    fn corrupt_adler32_accepted_by_default() {
        let png = craft_valid_1x1_png();
        let corrupt = corrupt_idat_adler(&png);
        let result = decode_png(
            &corrupt,
            &crate::decode::PngDecodeConfig::none(),
            &Unstoppable,
        );
        assert!(
            result.is_ok(),
            "corrupt Adler-32 should be accepted by default: {:?}",
            result.err()
        );
    }

    #[test]
    fn default_accepts_all_corruption() {
        let png = craft_valid_1x1_png();

        // Corrupt both IHDR CRC and Adler-32
        let mut corrupt = corrupt_chunk_crc(&png, b"IHDR");
        corrupt = corrupt_idat_adler(&corrupt);

        let result = decode_png(
            &corrupt,
            &crate::decode::PngDecodeConfig::none(),
            &Unstoppable,
        );
        assert!(
            result.is_ok(),
            "default should accept all corruption: {:?}",
            result.err()
        );
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn badadler_fixture_rejected_with_strict() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/regression/badadler.png");
        let data = std::fs::read(&path).unwrap();
        let result = decode_png(
            &data,
            &crate::decode::PngDecodeConfig::strict(),
            &Unstoppable,
        );
        assert!(
            result.is_err(),
            "badadler.png should be rejected with strict"
        );
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn badadler_fixture_accepted_by_default() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/regression/badadler.png");
        let data = std::fs::read(&path).unwrap();
        let result = decode_png(&data, &crate::decode::PngDecodeConfig::none(), &Unstoppable);
        assert!(
            result.is_ok(),
            "badadler.png should decode by default (checksums skipped): {:?}",
            result.err()
        );
        let output = result.unwrap();
        assert!(
            output
                .warnings
                .contains(&crate::decode::PngWarning::DecompressionChecksumSkipped),
            "should have DecompressionChecksumSkipped warning"
        );
        // Verify we actually got pixel data
        assert!(output.info.width > 0 && output.info.height > 0);
    }

    #[test]
    fn valid_png_no_decode_warnings() {
        let png = craft_valid_1x1_png();
        let result = decode_png(&png, &crate::decode::PngDecodeConfig::none(), &Unstoppable);
        let output = result.unwrap();
        assert!(
            output.warnings.is_empty(),
            "valid PNG should have no warnings, got: {:?}",
            output.warnings,
        );
    }

    // ── Scalar dispatch tests (archmage for_each_token_permutation) ──

    #[cfg(feature = "_dev")]
    #[test]
    fn decode_scalar_regression_pngs() {
        use archmage::testing::{CompileTimePolicy, for_each_token_permutation};

        // Load regression test PNGs
        let regression_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("regression");
        if !regression_dir.exists() {
            eprintln!("Skipping: {} not found", regression_dir.display());
            return;
        }

        // Collect all PNG files
        let mut png_files: Vec<std::path::PathBuf> = Vec::new();
        for entry in std::fs::read_dir(&regression_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) == Some("png") {
                png_files.push(path);
            }
        }
        assert!(
            !png_files.is_empty(),
            "no test PNGs found in {}",
            regression_dir.display()
        );

        // Read all files once
        let test_data: Vec<(String, Vec<u8>)> = png_files
            .iter()
            .map(|p| {
                let name = p.file_name().unwrap().to_str().unwrap().to_string();
                let data = std::fs::read(p).unwrap();
                (name, data)
            })
            .collect();

        let report = for_each_token_permutation(CompileTimePolicy::Warn, |perm| {
            for (name, data) in &test_data {
                let is_apng = name.starts_with("apng_");
                if is_apng {
                    // Decode as APNG
                    match crate::decode::decode_apng(
                        data,
                        &crate::decode::PngDecodeConfig::none(),
                        None,
                    ) {
                        Ok(result) => {
                            assert!(
                                !result.frames.is_empty(),
                                "{name}: APNG decoded 0 frames (perm {perm:?})"
                            );
                        }
                        Err(e) => {
                            panic!("{name}: APNG decode failed (perm {perm:?}): {e}");
                        }
                    }
                } else {
                    // Decode as static PNG
                    match decode_png(data, &crate::decode::PngDecodeConfig::none(), &Unstoppable) {
                        Ok(output) => {
                            assert!(
                                output.info.width > 0 && output.info.height > 0,
                                "{name}: decoded 0×0 (perm {perm:?})"
                            );
                        }
                        Err(e) => {
                            // badadler.png is expected to fail with strict decode
                            if !name.contains("badadler") {
                                panic!("{name}: decode failed (perm {perm:?}): {e}");
                            }
                        }
                    }
                }
            }
        });
        eprintln!("decode scalar regression: {report}");
    }

    #[cfg(feature = "_dev")]
    #[test]
    fn encode_decode_roundtrip_all_tiers() {
        use archmage::testing::{CompileTimePolicy, for_each_token_permutation};

        // Create a small test image with patterns that exercise all filter types
        let mut pixels = Vec::new();
        for y in 0..8u8 {
            for x in 0..8u8 {
                pixels.push(Rgba {
                    r: x.wrapping_mul(31),
                    g: y.wrapping_mul(37),
                    b: x.wrapping_add(y).wrapping_mul(17),
                    a: 255,
                });
            }
        }
        let img = ImgVec::new(pixels, 8, 8);

        // Encode once (at default effort)
        let encoded = crate::encode::encode_rgba8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            None,
            &crate::encode::EncodeConfig::default(),
            None,
        )
        .unwrap();

        let report = for_each_token_permutation(CompileTimePolicy::Warn, |perm| {
            // Decode with each SIMD tier permutation
            let result = decode_png(
                &encoded,
                &crate::decode::PngDecodeConfig::none(),
                &Unstoppable,
            );
            let output = result.unwrap_or_else(|e| {
                panic!("decode failed (perm {perm:?}): {e}");
            });
            assert_eq!(output.info.width, 8);
            assert_eq!(output.info.height, 8);
        });
        eprintln!("encode-decode roundtrip tiers: {report}");
    }

    // ── Decode error paths ──────────────────────────────────────────

    #[test]
    fn decode_empty_data_errors() {
        let result = decode_png(&[], &crate::decode::PngDecodeConfig::none(), &Unstoppable);
        assert!(result.is_err());
    }

    #[test]
    fn decode_truncated_signature_errors() {
        let result = decode_png(
            &[0x89, 0x50, 0x4E],
            &crate::decode::PngDecodeConfig::none(),
            &Unstoppable,
        );
        assert!(result.is_err());
    }

    #[test]
    fn decode_valid_signature_but_no_ihdr() {
        let result = decode_png(
            &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A],
            &crate::decode::PngDecodeConfig::none(),
            &Unstoppable,
        );
        assert!(result.is_err());
    }

    #[test]
    fn probe_empty_data_errors() {
        let result = probe_png(&[]);
        assert!(result.is_err());
    }

    #[test]
    fn probe_valid_png_returns_info() {
        // Encode a small image and probe it
        let pixels: Vec<Rgb<u8>> = vec![Rgb { r: 0, g: 0, b: 0 }; 4];
        let img = imgref::Img::new(pixels, 2, 2);
        let encoded = crate::encode::encode_rgb8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB).unwrap(),
            None,
            &crate::encode::EncodeConfig::default()
                .with_compression(crate::types::Compression::Fastest),
            None,
        )
        .unwrap();
        let info = probe_png(&encoded).unwrap();
        assert_eq!(info.width, 2);
        assert_eq!(info.height, 2);
    }

    // ── 16-bit encode+decode roundtrips for all color types ─────────

    #[test]
    fn roundtrip_gray16_strict() {
        // Use values with nonzero low byte to prevent 16→8 reduction
        let pixels: Vec<rgb::Gray<u16>> = (0..16).map(|i| rgb::Gray(i * 4096 + 1)).collect();
        let img = imgref::Img::new(pixels.clone(), 4, 4);
        let encoded = crate::encode::encode_gray16(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::GRAY_SRGB)
                .unwrap(),
            None,
            &crate::encode::EncodeConfig::default()
                .with_compression(crate::types::Compression::Balanced),
            None,
        )
        .unwrap();
        let decoded = decode_png(
            &encoded,
            &crate::decode::PngDecodeConfig::strict(),
            &Unstoppable,
        )
        .unwrap();
        assert_eq!(decoded.info.width, 4);
        assert_eq!(decoded.info.height, 4);
        assert_eq!(decoded.info.bit_depth, 16);
        assert!(!decoded.info.has_alpha);
    }

    #[test]
    fn roundtrip_rgb16_strict() {
        let pixels: Vec<Rgb<u16>> = (0..16)
            .map(|i| Rgb {
                r: i * 4096 + 1,
                g: i * 2048 + 3,
                b: i * 1024 + 7,
            })
            .collect();
        let img = imgref::Img::new(pixels, 4, 4);
        let encoded = crate::encode::encode_rgb16(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB).unwrap(),
            None,
            &crate::encode::EncodeConfig::default()
                .with_compression(crate::types::Compression::Balanced),
            None,
        )
        .unwrap();
        let decoded = decode_png(
            &encoded,
            &crate::decode::PngDecodeConfig::strict(),
            &Unstoppable,
        )
        .unwrap();
        assert_eq!(decoded.info.width, 4);
        assert_eq!(decoded.info.bit_depth, 16);
    }

    #[test]
    fn roundtrip_rgba16_strict() {
        let pixels: Vec<Rgba<u16>> = (0..16)
            .map(|i| Rgba {
                r: i * 4096 + 1,
                g: i * 2048 + 3,
                b: i * 1024 + 7,
                a: 65535 - i * 1000,
            })
            .collect();
        let img = imgref::Img::new(pixels, 4, 4);
        let encoded = crate::encode::encode_rgba16(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            None,
            &crate::encode::EncodeConfig::default()
                .with_compression(crate::types::Compression::Balanced),
            None,
        )
        .unwrap();
        let decoded = decode_png(
            &encoded,
            &crate::decode::PngDecodeConfig::strict(),
            &Unstoppable,
        )
        .unwrap();
        assert_eq!(decoded.info.width, 4);
        assert_eq!(decoded.info.bit_depth, 16);
        assert!(decoded.info.has_alpha);
    }

    // ── All 8-bit color types roundtrip ─────────────────────────────

    #[test]
    fn roundtrip_gray8_strict() {
        let pixels: Vec<Gray<u8>> = (0..16).map(|i| Gray((i * 16) as u8)).collect();
        let img = imgref::Img::new(pixels, 4, 4);
        let encoded = crate::encode::encode_gray8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::GRAY_SRGB)
                .unwrap(),
            None,
            &crate::encode::EncodeConfig::default()
                .with_compression(crate::types::Compression::Balanced),
            None,
        )
        .unwrap();
        let decoded = decode_png(
            &encoded,
            &crate::decode::PngDecodeConfig::strict(),
            &Unstoppable,
        )
        .unwrap();
        assert_eq!(decoded.info.width, 4);
        assert_eq!(decoded.info.bit_depth, 8);
    }

    #[test]
    fn roundtrip_rgb8_strict() {
        let pixels: Vec<Rgb<u8>> = (0..16)
            .map(|i| Rgb {
                r: (i * 16) as u8,
                g: (i * 8) as u8,
                b: (i * 4) as u8,
            })
            .collect();
        let img = imgref::Img::new(pixels, 4, 4);
        let encoded = crate::encode::encode_rgb8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB).unwrap(),
            None,
            &crate::encode::EncodeConfig::default()
                .with_compression(crate::types::Compression::Balanced),
            None,
        )
        .unwrap();
        let decoded = decode_png(
            &encoded,
            &crate::decode::PngDecodeConfig::strict(),
            &Unstoppable,
        )
        .unwrap();
        assert_eq!(decoded.info.width, 4);
    }

    #[test]
    fn roundtrip_rgba8_strict() {
        let pixels: Vec<Rgba<u8>> = (0..16)
            .map(|i| Rgba {
                r: (i * 16) as u8,
                g: (i * 8) as u8,
                b: (i * 4) as u8,
                a: 200,
            })
            .collect();
        let img = imgref::Img::new(pixels, 4, 4);
        let encoded = crate::encode::encode_rgba8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            None,
            &crate::encode::EncodeConfig::default()
                .with_compression(crate::types::Compression::Balanced),
            None,
        )
        .unwrap();
        let decoded = decode_png(
            &encoded,
            &crate::decode::PngDecodeConfig::strict(),
            &Unstoppable,
        )
        .unwrap();
        assert_eq!(decoded.info.width, 4);
        assert!(decoded.info.has_alpha);
    }

    // ── High effort encode+decode (exercises brute-force compress paths) ──
    //
    // The rgb8@24 / rgba8@27 / rgb16@22 high-effort roundtrips were removed as
    // duplicates of the canonical effort coverage in `encode.rs`. Only the
    // gray8 maniac case is kept here for its unique stack-overflow regression
    // guard (macOS Intel + `unchecked`). High-effort tests are #[ignore]d —
    // run with `cargo test -- --ignored`.

    #[test]
    #[ignore = "high-effort compression; run with --ignored"]
    #[cfg(not(target_arch = "wasm32"))] // spawns a thread for larger stack
    fn roundtrip_gray8_effort_30_maniac() {
        // Run in a thread with an explicit 16 MiB stack to avoid stack
        // overflow on platforms where the default test-thread stack is
        // small (observed on macOS Intel with the `unchecked` feature).
        let result = std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                let pixels: Vec<Gray<u8>> = (0..64).map(|i| Gray((i * 4) as u8)).collect();
                let img = imgref::Img::new(pixels, 8, 8);
                let encoded = crate::encode::encode_gray8(
                    zenpixels::PixelView::from_imgref(
                        img.as_ref(),
                        zenpixels::ColorSpace::GRAY_SRGB,
                    )
                    .unwrap(),
                    None,
                    &crate::encode::EncodeConfig::default()
                        .with_compression(crate::types::Compression::Maniac),
                    None,
                )
                .unwrap();
                let decoded = decode_png(
                    &encoded,
                    &crate::decode::PngDecodeConfig::strict(),
                    &Unstoppable,
                )
                .unwrap();
                assert_eq!(decoded.info.width, 8);
            })
            .expect("failed to spawn thread")
            .join();
        if let Err(e) = result {
            std::panic::resume_unwind(e);
        }
    }

    // ── Decode config builder ───────────────────────────────────────

    #[test]
    fn decode_config_builders_chain() {
        let config = crate::decode::PngDecodeConfig::none()
            .with_max_pixels(1000)
            .with_max_memory(50000)
            .with_skip_decompression_checksum(false)
            .with_skip_critical_chunk_crc(false);
        assert_eq!(config.max_pixels, Some(1000));
        assert_eq!(config.max_memory_bytes, Some(50000));
        assert!(!config.skip_decompression_checksum);
        assert!(!config.skip_critical_chunk_crc);
    }

    // ── build_png_info covers metadata paths ────────────────────────

    #[test]
    fn build_png_info_with_cicp() {
        let ihdr = Ihdr::parse(&make_ihdr(8, 8, 8, 2, 0)).unwrap();
        let mut ancillary = crate::chunk::ancillary::PngAncillary {
            cicp: Some([1, 13, 0, 1]),
            ..Default::default()
        };
        let info = build_png_info(&ihdr, &mut ancillary);
        assert!(info.cicp.is_some());
    }

    #[test]
    fn build_png_info_minimal() {
        let ihdr = Ihdr::parse(&make_ihdr(4, 4, 8, 6, 0)).unwrap();
        let mut ancillary = crate::chunk::ancillary::PngAncillary::default();
        let info = build_png_info(&ihdr, &mut ancillary);
        assert_eq!(info.width, 4);
        assert_eq!(info.height, 4);
        assert!(info.has_alpha);
        assert_eq!(info.sequence, zencodec::ImageSequence::Single);
        assert!(info.icc_profile.is_none());
        assert!(info.exif.is_none());
        assert!(info.xmp.is_none());
        assert!(info.source_gamma.is_none());
        assert!(info.srgb_intent.is_none());
        assert!(info.chromaticities.is_none());
        assert!(info.cicp.is_none());
    }
}
