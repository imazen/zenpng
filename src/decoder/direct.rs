//! Direct zero-copy caller-buffer PNG decoding.
//!
//! Decodes and unfilters non-interlaced PNGs straight into caller-provided
//! strided byte buffers with zero full-frame intermediate pixel allocations,
//! supporting both single-threaded and two-thread pipelined decode, `iDOT`
//! parallel decode, stored-block fast paths, and single-IDAT tail-of-buffer
//! one-shot inflate for expanding formats (e.g. Palette8 → RGB8).

use alloc::borrow::Cow;
use alloc::vec::Vec;

#[allow(unused_imports)]
use whereat::at;
use zenpixels::{ColorSpace, PixelFormat, Primaries, SignalRange, Transfer};

use crate::chunk::PNG_SIGNATURE;
use crate::chunk::ancillary::PngAncillary;
use crate::decode::PngInfo;
use crate::error::PngError;

use super::postprocess::RowExpander;
use super::row::{ParsedHeader, RowDecoder};
use super::{
    OneshotOutcome, build_png_info, checksum_policy_for, idot, pipeline, row, single_idat_slice,
    try_decode_stored_into, try_idot_parallel_parsed, try_oneshot_inflate,
    unfilter_tail_and_expand,
};

/// Target pixel layout for [`decode_into_target_strided`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DirectTarget {
    Rgb8,
    Rgb16,
    RgbF32,
    RgbaF32,
    GrayF32,
}

/// Re-tag a native output format with the transfer function and color
/// primaries signaled by the `cICP` chunk, when present and recognized.
fn enrich_format_from_cicp(spec: PixelFormat, cicp: Option<zencodec::Cicp>) -> PixelFormat {
    let Some(c) = cicp.filter(|c| c.matrix_coefficients == 0) else {
        return spec;
    };
    let layout = spec.layout();
    let alpha = spec.color().alpha();
    let transfer = Transfer::from_cicp(c.transfer_characteristics).unwrap_or(Transfer::Unknown);
    let range = if c.full_range {
        SignalRange::Full
    } else {
        SignalRange::Narrow
    };
    let color = if layout.order().is_gray_family() {
        ColorSpace::gray(transfer, range, alpha, None)
    } else {
        ColorSpace::rgb(
            Primaries::from_cicp(c.color_primaries).unwrap_or(Primaries::Unknown),
            transfer,
            range,
            alpha,
            None,
        )
    };
    PixelFormat::new(layout, color).unwrap_or(spec)
}

/// Decode a non-interlaced PNG in its **native** output format straight into
/// `dst_bytes` (row `y` at byte offset `y * dst_stride`, holding
/// `expander.out_row_bytes()` active bytes).
///
/// Never allocates a full-frame pixel buffer. When `exact_packed` is true (the
/// destination buffer is exact `(w, h)` with no stride padding to preserve),
/// single-IDAT expanding formats (like Palette8 → RGB8) can inflate directly
/// into the tail of `dst_bytes` in one shot with zero streaming decompressor
/// allocation.
///
/// Returns the finalized [`PngAncillary`] (with post-IDAT metadata populated).
#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_native_into_strided<'a>(
    data: Cow<'a, [u8]>,
    mut parsed: ParsedHeader,
    dst_bytes: &mut [u8],
    dst_stride: usize,
    exact_packed: bool,
    config: &crate::decode::PngDecoderConfig,
    pulse: &dyn how_far::Pulse,
) -> crate::error::Result<PngAncillary> {
    let ihdr = parsed.ihdr;
    let h = ihdr.height as usize;
    let first_idat_pos = parsed.first_idat_pos;
    let stride = parsed.stride;
    let bpp = parsed.bpp;
    let alloc_pref = config.alloc_pref();

    let expander = RowExpander::new(&ihdr, &parsed.ancillary)?;
    let out_row_bytes = expander.out_row_bytes();
    let raw_row_bytes = ihdr.raw_row_bytes()?;
    let is_copy = expander.is_copy();

    if h == 0 {
        row::finish_metadata_from_data(
            &data,
            first_idat_pos,
            &mut parsed.ancillary,
            config.skip_critical_chunk_crc,
            &mut parsed.chunk_warnings,
        );
        return Ok(parsed.ancillary);
    }

    let required_bytes = (h - 1)
        .checked_mul(dst_stride)
        .and_then(|v| v.checked_add(out_row_bytes))
        .ok_or_else(|| {
            at!(PngError::InvalidBuffer(
                "destination stride overflow".into()
            ))
        })?;
    if dst_bytes.len() < required_bytes {
        return Err(at!(PngError::InvalidBuffer(alloc::format!(
            "destination buffer too small: {} < {required_bytes}",
            dst_bytes.len()
        ))));
    }
    let dst_active = &mut dst_bytes[..required_bytes];

    // Path 1: Stored-block (uncompressed) fast path straight into strided dst.
    if is_copy
        && let Some(res) = try_decode_stored_into(
            &data,
            first_idat_pos,
            config.skip_critical_chunk_crc,
            config.skip_decompression_checksum,
            h,
            stride,
            raw_row_bytes,
            dst_active,
            dst_stride,
            bpp,
            alloc_pref,
            pulse,
        )
    {
        res?;
        row::finish_metadata_from_data(
            &data,
            first_idat_pos,
            &mut parsed.ancillary,
            config.skip_critical_chunk_crc,
            &mut parsed.chunk_warnings,
        );
        return Ok(parsed.ancillary);
    }

    // Path 2: Parallel `iDOT` decode straight into strided dst.
    let sink = if is_copy {
        idot::Sink::Raw
    } else {
        idot::Sink::Post {
            expander: &expander,
        }
    };
    if matches!(
        try_idot_parallel_parsed(
            &data,
            &ihdr,
            parsed.idot.as_deref(),
            config,
            sink,
            dst_active,
            dst_stride,
            pulse,
        )?,
        idot::Outcome::Done
    ) {
        row::finish_metadata_from_data(
            &data,
            first_idat_pos,
            &mut parsed.ancillary,
            config.skip_critical_chunk_crc,
            &mut parsed.chunk_warnings,
        );
        return Ok(parsed.ancillary);
    }

    let pipelined = pipeline::worth_it(&ihdr, config.effective_max_threads());

    // Path 3: Single-IDAT one-shot tail-of-buffer inflate for expanding formats
    // (e.g. Palette8 → RGB8) when the destination has no padding bytes to keep.
    if !pipelined
        && !is_copy
        && exact_packed
        && dst_stride == out_row_bytes
        && out_row_bytes >= stride
        && let Some(idat) = single_idat_slice(&data, first_idat_pos)
        && let Some(filtered_total) = stride.checked_mul(h)
        && let Some(out_total) = out_row_bytes.checked_mul(h)
        && filtered_total <= out_total
        && dst_active.len() >= out_total
    {
        let tail_start = out_total - filtered_total;
        let policy = checksum_policy_for(config.skip_decompression_checksum, true);
        if let OneshotOutcome::Done { .. } = try_oneshot_inflate(
            idat,
            &mut dst_active[tail_start..out_total],
            filtered_total,
            policy,
            pulse,
        )? {
            unfilter_tail_and_expand(
                &mut dst_active[..out_total],
                tail_start,
                h,
                stride,
                raw_row_bytes,
                out_row_bytes,
                bpp,
                &expander,
                alloc_pref,
                pulse,
            )?;
            row::finish_metadata_from_data(
                &data,
                first_idat_pos,
                &mut parsed.ancillary,
                config.skip_critical_chunk_crc,
                &mut parsed.chunk_warnings,
            );
            return Ok(parsed.ancillary);
        }
    }

    // Paths 4 & 5: Streaming (2t pipelined or 1t serial) with ChecksumPolicy::Ignore
    // when checksum verification is disabled (callers don't surface PngWarning).
    let mut reader = RowDecoder::from_parsed(data, parsed, config, true)?;

    #[cfg(not(target_arch = "wasm32"))]
    if pipelined {
        let bpp = reader.bpp();
        if is_copy {
            reader = pipeline::run(reader, h, pulse, |y, f| {
                pipeline::unfilter_into_strided(dst_active, y, raw_row_bytes, dst_stride, f, bpp)
            })?;
        } else {
            let mut prev = crate::alloc_util::alloc_zeroed(alloc_pref, false, raw_row_bytes)?;
            let mut cur = crate::alloc_util::alloc_zeroed(alloc_pref, false, raw_row_bytes)?;
            reader = pipeline::run(reader, h, pulse, |y, f| {
                if y == 0 {
                    row::unfilter_first_row_from(f[0], &f[1..1 + raw_row_bytes], &mut cur, bpp)?;
                } else {
                    row::unfilter_row_from(f[0], &f[1..1 + raw_row_bytes], &mut cur, &prev, bpp)?;
                }
                let row_start = y * dst_stride;
                expander.expand(&cur, &mut dst_active[row_start..row_start + out_row_bytes]);
                core::mem::swap(&mut cur, &mut prev);
                Ok(())
            })?;
        }
        reader.finish_metadata();
        return Ok(reader.into_ancillary());
    }

    let end = |y: usize| {
        at!(PngError::Truncated(alloc::format!(
            "image data ends at row {y}"
        )))
    };

    let observe = pulse.may_report() || pulse.may_stop();
    let row_pace = (h as u64 / 32).clamp(1, 16);
    let mut paced = how_far::Paced::new(pulse, row_pace);
    if is_copy {
        // Unfilter straight from the inflate window into caller's strided dst,
        // referencing row `y - 1` directly in `dst_active` via `split_at_mut`.
        match reader.next_first_raw_row_direct_with_pulse(&mut dst_active[..raw_row_bytes], pulse) {
            Some(Ok(())) => {}
            Some(Err(e)) => return Err(e),
            None => return Err(end(0)),
        }
        if observe {
            paced.step(1).map_err(|e| at!(PngError::from(e)))?;
        }

        for y in 1..h {
            let row_start = y * dst_stride;
            let (done, rest) = dst_active.split_at_mut(row_start);
            let prev_start = (y - 1) * dst_stride;
            let prev = &done[prev_start..prev_start + raw_row_bytes];
            let dest = &mut rest[..raw_row_bytes];
            match reader.next_raw_row_direct_with_pulse(dest, prev, pulse) {
                Some(Ok(())) => {}
                Some(Err(e)) => return Err(e),
                None => return Err(end(y)),
            }
            if observe {
                paced.step(1).map_err(|e| at!(PngError::from(e)))?;
            }
        }
    } else {
        for y in 0..h {
            let raw = match reader.next_raw_row_with_pulse(pulse) {
                Some(r) => r?,
                None => return Err(end(y)),
            };
            let row_start = y * dst_stride;
            expander.expand(raw, &mut dst_active[row_start..row_start + out_row_bytes]);
            if observe {
                paced.step(1).map_err(|e| at!(PngError::from(e)))?;
            }
        }
    }
    if observe {
        paced.finish().map_err(|e| at!(PngError::from(e)))?;
    }

    reader.finish_stream_with_pulse(pulse)?;
    reader.finish_metadata();
    Ok(reader.into_ancillary())
}

/// Decode a non-interlaced PNG into a caller-provided strided destination buffer
/// of pixel layout [`DirectTarget`], with zero full-frame intermediate pixel
/// allocations.
///
/// Returns `Ok(Some(PngInfo))` when handled directly, or `Ok(None)` when the
/// caller should fall back to full-frame decode (Adam7 interlaced PNGs or
/// unsupported color conversions).
#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_into_target_strided(
    data: &[u8],
    dst_bytes: &mut [u8],
    dst_width: usize,
    dst_height: usize,
    dst_stride: usize,
    target: DirectTarget,
    limits: &zencodec::ResourceLimits,
    config: &crate::decode::PngDecoderConfig,
    pulse: &dyn how_far::Pulse,
) -> crate::error::Result<Option<PngInfo>> {
    pulse.check().map_err(|e| at!(PngError::from(e)))?;
    limits
        .check_input_size(data.len() as u64)
        .map_err(|e| at!(PngError::LimitExceeded(e)))?;

    // Adam7 interlaced PNGs scatter pixels across 7 passes — fall back cleanly.
    if data.len() >= 29 && data[..8] == PNG_SIGNATURE && data[28] == 1 {
        return Ok(None);
    }

    let mut parsed = row::parse_header(data, config)?;
    let ihdr = parsed.ihdr;
    limits
        .check_dimensions(ihdr.width, ihdr.height)
        .map_err(|e| at!(PngError::LimitExceeded(e)))?;

    let w = ihdr.width as usize;
    let h = ihdr.height as usize;
    let has_trns = parsed.ancillary.trns.is_some();
    let cicp = parsed
        .ancillary
        .cicp
        .map(|c| zencodec::Cicp::new(c[0], c[1], c[2], c[3] != 0));
    let native_desc = enrich_format_from_cicp(
        crate::codec::native_output_descriptor(ihdr.color_type, ihdr.bit_depth, has_trns),
        cicp,
    );
    let is_standard_srgb = matches!(
        native_desc.color(),
        ColorSpace::Rgb {
            primaries: Primaries::Bt709,
            transfer: Transfer::Srgb,
            range: SignalRange::Full,
            diffuse_white: None,
            ..
        } | ColorSpace::Gray {
            transfer: Transfer::Srgb,
            range: SignalRange::Full,
            diffuse_white: None,
            ..
        }
    );
    let full_fit = dst_width >= w && dst_height >= h;
    let exact_packed = dst_width == w && dst_height == h;

    // Route 1: Native output matches target directly (covers RGB8, Palette→RGB8,
    // RGB16, plus RGB8+tRNS→RGB8 and Palette+tRNS→RGB8 when sRGB since dropping
    // straight alpha leaves RGB channels unchanged).
    if full_fit
        && ((target == DirectTarget::Rgb8
            && is_standard_srgb
            && ((ihdr.color_type == 2 && ihdr.bit_depth == 8) || ihdr.color_type == 3))
            || (target == DirectTarget::Rgb16 && ihdr.color_type == 2 && ihdr.bit_depth == 16))
    {
        // For RGB8+tRNS / Palette+tRNS → RGB8 and RGB16+tRNS → RGB16, temporarily
        // detach `trns` so the native expander emits 3-channel RGB straight into
        // `dst_bytes`, then restore it so `PngInfo.has_alpha` stays accurate.
        let saved_trns = parsed.ancillary.trns.take();
        let mut ancillary = decode_native_into_strided(
            Cow::Borrowed(data),
            parsed,
            dst_bytes,
            dst_stride,
            exact_packed,
            config,
            pulse,
        )?;
        ancillary.trns = saved_trns;
        return Ok(Some(build_png_info(&ihdr, &mut ancillary)));
    }

    // Route 2: Direct per-row fast path for RGBA8 / Gray8 / GrayAlpha8 → RGB8
    // without an intermediate native-row expansion copy.
    if full_fit
        && target == DirectTarget::Rgb8
        && is_standard_srgb
        && ihdr.bit_depth == 8
        && matches!(ihdr.color_type, 0 | 4 | 6)
    {
        let mut ancillary =
            decode_fast_u8_to_rgb8_strided(data, parsed, dst_bytes, dst_stride, config, pulse)?;
        return Ok(Some(build_png_info(&ihdr, &mut ancillary)));
    }

    // Route 3: Universal per-row streaming conversion (zero full-frame alloc;
    // handles 16-bit, F32 linear targets, non-sRGB cICP, sub-byte gray, and
    // smaller destination buffers with row/column clipping).
    decode_via_row_converter_strided(
        data,
        parsed,
        native_desc,
        dst_bytes,
        dst_width,
        dst_height,
        dst_stride,
        target,
        config,
        pulse,
    )
}

/// Fast direct per-row decode for 8-bit Gray (`ct=0`), GrayAlpha (`ct=4`), and
/// RGBA (`ct=6`) into strided RGB8, avoiding any intermediate `RowExpander` buffer.
#[allow(clippy::too_many_arguments)]
fn decode_fast_u8_to_rgb8_strided(
    data: &[u8],
    parsed: ParsedHeader,
    dst_bytes: &mut [u8],
    dst_stride: usize,
    config: &crate::decode::PngDecoderConfig,
    pulse: &dyn how_far::Pulse,
) -> crate::error::Result<PngAncillary> {
    let ihdr = parsed.ihdr;
    let w = ihdr.width as usize;
    let h = ihdr.height as usize;
    let ct = ihdr.color_type;
    let raw_row_bytes = ihdr.raw_row_bytes()?;
    let out_row_bytes = w * 3;
    let alloc_pref = config.alloc_pref();

    let convert_row = |raw: &[u8], dst: &mut [u8]| -> crate::error::Result<()> {
        match ct {
            6 => garb::bytes::rgba_to_rgb(raw, dst)
                .map_err(|e| at!(PngError::InvalidBuffer(alloc::format!("{e}")))),
            0 => {
                for (o, &g) in dst.as_chunks_mut::<3>().0.iter_mut().zip(raw) {
                    *o = [g, g, g];
                }
                Ok(())
            }
            4 => {
                for (o, i) in dst
                    .as_chunks_mut::<3>()
                    .0
                    .iter_mut()
                    .zip(raw.as_chunks::<2>().0)
                {
                    *o = [i[0], i[0], i[0]];
                }
                Ok(())
            }
            _ => unreachable!(),
        }
    };

    let pipelined = pipeline::worth_it(&ihdr, config.effective_max_threads());
    let mut reader = RowDecoder::from_parsed(Cow::Borrowed(data), parsed, config, true)?;

    #[cfg(not(target_arch = "wasm32"))]
    if pipelined {
        let bpp = reader.bpp();
        let mut prev = crate::alloc_util::alloc_zeroed(alloc_pref, false, raw_row_bytes)?;
        let mut cur = crate::alloc_util::alloc_zeroed(alloc_pref, false, raw_row_bytes)?;
        reader = pipeline::run(reader, h, pulse, |y, f| {
            row::unfilter_row_from(f[0], &f[1..1 + raw_row_bytes], &mut cur, &prev, bpp)?;
            let row_start = y * dst_stride;
            convert_row(&cur, &mut dst_bytes[row_start..row_start + out_row_bytes])?;
            core::mem::swap(&mut cur, &mut prev);
            Ok(())
        })?;
        reader.finish_metadata();
        return Ok(reader.into_ancillary());
    }

    let observe = pulse.may_report() || pulse.may_stop();
    let row_pace = (h as u64 / 32).clamp(1, 16);
    let mut paced = how_far::Paced::new(pulse, row_pace);
    for y in 0..h {
        let raw = match reader.next_raw_row_with_pulse(pulse) {
            Some(r) => r?,
            None => {
                return Err(at!(PngError::Truncated(alloc::format!(
                    "image data ends at row {y}"
                ))));
            }
        };
        let row_start = y * dst_stride;
        convert_row(raw, &mut dst_bytes[row_start..row_start + out_row_bytes])?;
        if observe {
            paced.step(1).map_err(|e| at!(PngError::from(e)))?;
        }
    }
    if observe {
        paced.finish().map_err(|e| at!(PngError::from(e)))?;
    }

    reader.finish_stream_with_pulse(pulse)?;
    reader.finish_metadata();
    Ok(reader.into_ancillary())
}

/// Universal per-row strided converter handling all remaining non-interlaced
/// formats (16-bit, F32 linear targets, non-sRGB `cICP`, sub-byte gray, and
/// clipped destination dimensions) with zero full-frame intermediate allocation.
#[allow(clippy::too_many_arguments)]
fn decode_via_row_converter_strided(
    data: &[u8],
    parsed: ParsedHeader,
    native_desc: PixelFormat,
    dst_bytes: &mut [u8],
    dst_width: usize,
    dst_height: usize,
    dst_stride: usize,
    target: DirectTarget,
    config: &crate::decode::PngDecoderConfig,
    pulse: &dyn how_far::Pulse,
) -> crate::error::Result<Option<PngInfo>> {
    let ihdr = parsed.ihdr;
    let w = ihdr.width as usize;
    let h = ihdr.height as usize;
    let copy_w = w.min(dst_width);
    let copy_h = h.min(dst_height);
    let raw_row_bytes = ihdr.raw_row_bytes()?;
    let alloc_pref = config.alloc_pref();

    let expander = RowExpander::new(&ihdr, &parsed.ancillary)?;
    let native_row_bytes = expander.out_row_bytes();
    let is_native_u16 = ihdr.bit_depth == 16;

    // For `DirectTarget::Rgb16` on native 16-bit PNGs, convert directly at 16-bit
    // (matching `codec::to_rgb16`, which keeps full 16-bit precision).
    let (converter, conv_row_bytes) = if target == DirectTarget::Rgb16 && is_native_u16 {
        (None, 0)
    } else {
        let u8_target_desc = match target {
            DirectTarget::Rgb8 | DirectTarget::Rgb16 | DirectTarget::RgbF32 => {
                PixelFormat::RGB8_SRGB
            }
            DirectTarget::RgbaF32 => PixelFormat::RGBA8_SRGB,
            DirectTarget::GrayF32 => PixelFormat::GRAY8_SRGB,
        };
        if native_desc.layout() == u8_target_desc.layout() {
            (None, 0)
        } else {
            // Typed convenience targets operate on existing coded samples in the
            // native layout (matching `codec::to_imgvec`).
            let input_spec = crate::pixel::default_spec(native_desc.layout());
            let policy = zenpixels_convert::ConvertPolicy::permissive();
            let Ok(conv) =
                zenpixels_convert::RowPlan::build(&input_spec, &u8_target_desc, &policy, None)
            else {
                return Ok(None);
            };
            (Some(conv), w * u8_target_desc.layout().bytes_per_pixel())
        }
    };

    let mut native_scratch = if expander.is_copy() {
        Vec::new()
    } else {
        crate::alloc_util::alloc_zeroed(alloc_pref, false, native_row_bytes)?
    };
    let mut conv_scratch = if conv_row_bytes > 0 {
        crate::alloc_util::alloc_zeroed(alloc_pref, false, conv_row_bytes)?
    } else {
        Vec::new()
    };

    let has_trns = parsed.ancillary.trns.is_some();
    let ct = ihdr.color_type;

    let mut emit_row = |y: usize, raw: &[u8]| {
        if y >= copy_h || copy_w == 0 {
            return;
        }
        let native_row: &[u8] = if expander.is_copy() {
            &raw[..native_row_bytes]
        } else {
            expander.expand(raw, &mut native_scratch);
            &native_scratch
        };

        let row_start = y * dst_stride;

        if target == DirectTarget::Rgb16 && is_native_u16 {
            write_u16_native_to_rgb16(
                ct,
                has_trns,
                native_row,
                &mut dst_bytes[row_start..row_start + copy_w * 6],
                copy_w,
            );
            return;
        }

        let u8_row: &[u8] = if let Some(ref conv) = converter {
            let _ = conv.convert_row_at(y as u32, native_row, &mut conv_scratch, w as u32);
            &conv_scratch
        } else {
            native_row
        };

        write_u8_to_target(target, u8_row, dst_bytes, row_start, copy_w);
    };

    let pipelined = pipeline::worth_it(&ihdr, config.effective_max_threads());
    let mut reader = RowDecoder::from_parsed(Cow::Borrowed(data), parsed, config, true)?;

    #[cfg(not(target_arch = "wasm32"))]
    if pipelined {
        let bpp = reader.bpp();
        let mut prev = crate::alloc_util::alloc_zeroed(alloc_pref, false, raw_row_bytes)?;
        let mut cur = crate::alloc_util::alloc_zeroed(alloc_pref, false, raw_row_bytes)?;
        reader = pipeline::run(reader, h, pulse, |y, f| {
            row::unfilter_row_from(f[0], &f[1..1 + raw_row_bytes], &mut cur, &prev, bpp)?;
            emit_row(y, &cur);
            core::mem::swap(&mut cur, &mut prev);
            Ok(())
        })?;
        reader.finish_metadata();
        let mut ancillary = reader.into_ancillary();
        return Ok(Some(build_png_info(&ihdr, &mut ancillary)));
    }

    let observe = pulse.may_report() || pulse.may_stop();
    let row_pace = (h as u64 / 32).clamp(1, 16);
    let mut paced = how_far::Paced::new(pulse, row_pace);
    for y in 0..h {
        let raw = match reader.next_raw_row_with_pulse(pulse) {
            Some(r) => r?,
            None => {
                return Err(at!(PngError::Truncated(alloc::format!(
                    "image data ends at row {y}"
                ))));
            }
        };
        emit_row(y, raw);
        if observe {
            paced.step(1).map_err(|e| at!(PngError::from(e)))?;
        }
    }
    if observe {
        paced.finish().map_err(|e| at!(PngError::from(e)))?;
    }

    reader.finish_stream_with_pulse(pulse)?;
    reader.finish_metadata();
    let mut ancillary = reader.into_ancillary();
    Ok(Some(build_png_info(&ihdr, &mut ancillary)))
}

/// Write `copy_w` pixels from native-endian 16-bit PNG expanded row into `Rgb<u16>` bytes.
fn write_u16_native_to_rgb16(
    color_type: u8,
    has_trns: bool,
    native_row: &[u8],
    dst_row: &mut [u8],
    copy_w: usize,
) {
    match (color_type, has_trns) {
        (2, false) => {
            // Native Rgb16 → Rgb16
            dst_row.copy_from_slice(&native_row[..copy_w * 6]);
        }
        (2, true) | (6, _) => {
            // Native Rgba16 → drop alpha
            for (o, i) in dst_row
                .as_chunks_mut::<6>()
                .0
                .iter_mut()
                .zip(native_row.as_chunks::<8>().0)
                .take(copy_w)
            {
                o.copy_from_slice(&i[..6]);
            }
        }
        (0, false) => {
            // Native Gray16 → [v, v, v]
            for (o, i) in dst_row
                .as_chunks_mut::<6>()
                .0
                .iter_mut()
                .zip(native_row.as_chunks::<2>().0)
                .take(copy_w)
            {
                o[0..2].copy_from_slice(i);
                o[2..4].copy_from_slice(i);
                o[4..6].copy_from_slice(i);
            }
        }
        (0, true) | (4, _) => {
            // Native GrayAlpha16 → [v, v, v]
            for (o, i) in dst_row
                .as_chunks_mut::<6>()
                .0
                .iter_mut()
                .zip(native_row.as_chunks::<4>().0)
                .take(copy_w)
            {
                o[0..2].copy_from_slice(&i[0..2]);
                o[2..4].copy_from_slice(&i[0..2]);
                o[4..6].copy_from_slice(&i[0..2]);
            }
        }
        _ => unreachable!("16-bit PNG color type"),
    }
}

/// Write `copy_w` pixels from an sRGB u8 row into the caller's target row.
fn write_u8_to_target(
    target: DirectTarget,
    u8_row: &[u8],
    dst_bytes: &mut [u8],
    row_start: usize,
    copy_w: usize,
) {
    use linear_srgb::default::srgb_u8_to_linear;

    match target {
        DirectTarget::Rgb8 => {
            let n = copy_w * 3;
            dst_bytes[row_start..row_start + n].copy_from_slice(&u8_row[..n]);
        }
        DirectTarget::Rgb16 => {
            let dst_row = &mut dst_bytes[row_start..row_start + copy_w * 6];
            for (o, &v) in dst_row
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(&u8_row[..copy_w * 3])
            {
                *o = (v as u16 * 257).to_ne_bytes();
            }
        }
        DirectTarget::RgbF32 => {
            let dst_row = &mut dst_bytes[row_start..row_start + copy_w * 12];
            for (o, &v) in dst_row
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(&u8_row[..copy_w * 3])
            {
                *o = srgb_u8_to_linear(v).to_ne_bytes();
            }
        }
        DirectTarget::RgbaF32 => {
            let dst_row = &mut dst_bytes[row_start..row_start + copy_w * 16];
            for (o, i) in dst_row
                .as_chunks_mut::<16>()
                .0
                .iter_mut()
                .zip(u8_row[..copy_w * 4].as_chunks::<4>().0)
            {
                o[0..4].copy_from_slice(&srgb_u8_to_linear(i[0]).to_ne_bytes());
                o[4..8].copy_from_slice(&srgb_u8_to_linear(i[1]).to_ne_bytes());
                o[8..12].copy_from_slice(&srgb_u8_to_linear(i[2]).to_ne_bytes());
                o[12..16].copy_from_slice(&(i[3] as f32 / 255.0).to_ne_bytes());
            }
        }
        DirectTarget::GrayF32 => {
            let dst_row = &mut dst_bytes[row_start..row_start + copy_w * 4];
            for (o, &g) in dst_row
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(&u8_row[..copy_w])
            {
                *o = srgb_u8_to_linear(g).to_ne_bytes();
            }
        }
    }
}
