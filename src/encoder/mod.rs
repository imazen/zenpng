//! PNG encode pipeline: filtering, compression, chunk assembly.

pub(crate) mod apng;
pub(crate) mod compress;
pub(crate) mod filter;
pub(crate) mod metadata;
pub(crate) mod segments;

use alloc::string::ToString;
use alloc::vec::Vec;

use enough::Stop;

use crate::chunk::PNG_SIGNATURE;
use crate::chunk::write::write_chunk;
use crate::error::PngError;
#[allow(unused_imports)]
use whereat::at;

pub(crate) use self::compress::{RowFormat, compress_filtered};
pub(crate) use self::metadata::{
    PngWriteMetadata, metadata_size_estimate, tail_ancillary_bytes, write_all_metadata,
    write_tail_ancillary,
};

/// Compression options passed through the pipeline.
pub(crate) struct CompressOptions<'a> {
    /// Run screening and refinement phases in parallel.
    pub parallel: bool,
    /// Preserve RGB sample codes even when alpha is zero.
    pub preserve_transparent_rgb: bool,
    /// Hard cancel — passed into zenflate, aborts mid-compression.
    pub cancel: &'a dyn Stop,
    /// Soft deadline — checked between phases/strategies and at zenflate checkpoints
    /// for graceful early finalization.
    pub deadline: &'a dyn Stop,
    /// Optional remaining-time query for cooperative zenflate `TimeBudget` sizing.
    /// Returns remaining nanoseconds, or `None` if unknown/unlimited.
    pub remaining_ns: Option<&'a dyn Fn() -> Option<u64>>,
    /// Maximum thread count for compression. 0 = no limit, 1 = single-threaded.
    pub max_threads: usize,
    /// Requested `iDOT` segment count (0/1 = one plain zlib stream).
    pub decode_segments: u32,
}

/// Statistics for one compression phase.
#[derive(Clone, Debug)]
#[doc(hidden)]
#[allow(dead_code)]
pub struct PhaseStat {
    pub name: alloc::string::String,
    pub duration_ns: u64,
    pub best_size: usize,
    pub evaluations: u32,
}

/// Collected per-phase statistics from compression.
#[derive(Clone, Debug, Default)]
#[doc(hidden)]
pub struct PhaseStats {
    pub phases: Vec<PhaseStat>,
    pub raw_size: usize,
}

/// The IDAT payload for `rows`: `iDOT` segments straight from the parallel
/// strip encoder when it can write them, otherwise one zlib stream from
/// [`compress_filtered`], re-split into segments if `opts` asks for them.
#[allow(clippy::too_many_arguments)]
fn compress_idat(
    rows: &[u8],
    row_bytes: usize,
    height: usize,
    format: RowFormat,
    effort: u32,
    opts: CompressOptions<'_>,
    stats: Option<&mut PhaseStats>,
) -> crate::error::Result<segments::Idat> {
    if let Some(idat) =
        compress::compress_segmented(rows, row_bytes, height, format, effort, &opts)?
    {
        return Ok(idat);
    }
    let seg_req = (opts.decode_segments, opts.max_threads, opts.cancel);
    let compressed = compress_filtered(rows, row_bytes, height, format, effort, opts, stats)?;
    finish_idat(compressed, row_bytes, height, format.bpp, effort, seg_req)
}

/// Optionally split the pipeline's zlib stream into `iDOT` segments.
fn finish_idat(
    compressed: Vec<u8>,
    row_bytes: usize,
    height: usize,
    bpp: usize,
    effort: u32,
    (requested, max_threads, cancel): (u32, usize, &dyn Stop),
) -> crate::error::Result<segments::Idat> {
    if effort == 0 {
        return Ok(segments::Idat::Single(compressed));
    }
    let n = segments::plan(requested, row_bytes, height);
    segments::segment(
        compressed,
        row_bytes,
        height,
        bpp,
        n,
        effort,
        max_threads,
        cancel,
    )
}

/// Options controlling palette-indexed PNG encoding.
pub(crate) struct IndexedWriteOptions {
    /// Row stride in bytes (`>= width`).
    pub stride: usize,
    /// Optional explicit PNG bit depth (`1`, `2`, `4`, or `8`); `None` selects minimum valid depth.
    pub explicit_bit_depth: Option<u8>,
    /// When `true`, emit caller `tRNS` verbatim (including trailing `255`s) when non-empty.
    /// When `false`, strip trailing `255`s via `truncate_trns`.
    pub verbatim_trns: bool,
}

/// Encode tightly-packed palette-indexed pixel data into a complete PNG file
/// (used by quantizer and lossless exact-palette downcast paths).
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_indexed_png(
    indices: &[u8],
    width: u32,
    height: u32,
    palette_rgb: &[u8],
    palette_alpha: Option<&[u8]>,
    write_meta: &PngWriteMetadata<'_>,
    effort: u32,
    opts: CompressOptions<'_>,
) -> crate::error::Result<Vec<u8>> {
    write_indexed_png_with_options(
        indices,
        width,
        height,
        palette_rgb,
        palette_alpha,
        write_meta,
        effort,
        opts,
        IndexedWriteOptions {
            stride: width as usize,
            explicit_bit_depth: None,
            verbatim_trns: false,
        },
    )
}

/// Encode palette-indexed pixel data with explicit stride, bit depth, and `tRNS` handling.
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_indexed_png_with_options(
    indices: &[u8],
    width: u32,
    height: u32,
    palette_rgb: &[u8],
    palette_alpha: Option<&[u8]>,
    write_meta: &PngWriteMetadata<'_>,
    effort: u32,
    mut opts: CompressOptions<'_>,
    idx_opts: IndexedWriteOptions,
) -> crate::error::Result<Vec<u8>> {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || width > 0x7fff_ffff || height > 0x7fff_ffff {
        return Err(at!(PngError::InvalidInput(
            "invalid PNG dimensions".to_string()
        )));
    }
    if !palette_rgb.len().is_multiple_of(3) {
        return Err(at!(PngError::InvalidBuffer(
            "palette RGB byte length must be a multiple of 3".to_string()
        )));
    }
    let n_colors = palette_rgb.len() / 3;
    if n_colors == 0 || n_colors > 256 {
        return Err(at!(PngError::InvalidBuffer(alloc::format!(
            "palette must have 1-256 entries, got {n_colors}"
        ))));
    }
    if let Some(alpha) = palette_alpha
        && alpha.len() > n_colors
    {
        return Err(at!(PngError::InvalidBuffer(alloc::format!(
            "tRNS alpha length {} exceeds palette size {n_colors}",
            alpha.len()
        ))));
    }

    // PNG-3: indexed PNG (color type 3) uses RGB PLTE entries, so a grayscale
    // ICC profile is incompatible with color type 3.
    if let Some(icc) = write_meta.generic.and_then(|g| g.icc_profile.as_deref())
        && zenpixels::IccColorSpace::from_icc(icc) == Some(zenpixels::IccColorSpace::Gray)
    {
        return Err(at!(PngError::InvalidInput(
            "grayscale ICC profile cannot be embedded in an indexed-color PNG".to_string()
        )));
    }

    let stride = idx_opts.stride;
    if stride < w {
        return Err(at!(PngError::InvalidBuffer(alloc::format!(
            "indexed row stride {stride} is smaller than width {w}"
        ))));
    }
    let min_len = (h - 1)
        .checked_mul(stride)
        .and_then(|v| v.checked_add(w))
        .ok_or_else(|| {
            at!(PngError::InvalidBuffer(
                "index buffer size overflow".to_string()
            ))
        })?;
    if indices.len() < min_len {
        return Err(at!(PngError::InvalidBuffer(
            "index buffer too small for dimensions and stride".to_string(),
        )));
    }

    let bit_depth = match idx_opts.explicit_bit_depth {
        Some(bd) => {
            if !matches!(bd, 1 | 2 | 4 | 8) {
                return Err(at!(PngError::InvalidInput(alloc::format!(
                    "invalid indexed PNG bit depth {bd} (must be 1, 2, 4, or 8)"
                ))));
            }
            let max_entries = 1usize << bd;
            if n_colors > max_entries {
                return Err(at!(PngError::InvalidInput(alloc::format!(
                    "palette of {n_colors} entries exceeds {bd}-bit maximum ({max_entries})"
                ))));
            }
            bd
        }
        None => select_bit_depth(n_colors),
    };

    validate_palette_indices_strided(indices, w, h, stride, n_colors, opts.cancel)?;

    let packed_rows = pack_all_rows_strided(indices, w, h, stride, bit_depth, opts.cancel)?;
    let row_bytes = packed_row_bytes(w, bit_depth);

    // Disable iDOT segmentation on sub-byte indexed PNGs (1/2/4-bit), matching
    // sub-byte grayscale (Apple ImageIO's parallel path mis-decodes sub-byte iDOT).
    if bit_depth < 8 {
        opts.decode_segments = 0;
    }

    // Compress with multi-strategy filter selection (bpp=1 for indexed)
    let idat = compress_idat(
        &packed_rows,
        row_bytes,
        h,
        RowFormat::INDEXED,
        effort,
        opts,
        None,
    )?;

    // Assemble PNG
    let trns_data: Option<alloc::borrow::Cow<'_, [u8]>> = if idx_opts.verbatim_trns {
        palette_alpha
            .filter(|a| !a.is_empty())
            .map(alloc::borrow::Cow::Borrowed)
    } else {
        truncate_trns(palette_alpha).map(alloc::borrow::Cow::Owned)
    };
    let est = 8usize
        .saturating_add(25)
        .saturating_add(12 + n_colors * 3)
        .saturating_add(trns_data.as_ref().map_or(0, |t| 12 + t.len()))
        .saturating_add(idat.file_len())
        .saturating_add(12)
        .saturating_add(metadata_size_estimate(write_meta));
    let mut out = Vec::new();
    out.try_reserve(est)
        .map_err(|e| at!(PngError::OutOfMemory(e.to_string())))?;

    out.extend_from_slice(&PNG_SIGNATURE);

    // IHDR
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = bit_depth;
    ihdr[9] = 3; // indexed color
    write_chunk(&mut out, b"IHDR", &ihdr)?;

    // Color metadata and generic metadata (before PLTE per PNG spec)
    write_all_metadata(&mut out, write_meta)?;

    // PLTE
    write_chunk(&mut out, b"PLTE", &palette_rgb[..n_colors * 3])?;

    // tRNS
    if let Some(trns) = &trns_data {
        write_chunk(&mut out, b"tRNS", trns)?;
    }

    // IDAT
    segments::write_idat(&mut out, &idat)?;

    // IEND
    write_tail_ancillary(&mut out, write_meta)?;
    write_chunk(&mut out, b"IEND", &[])?;

    Ok(out)
}

/// Encode truecolor/grayscale pixel data into a complete PNG file.
///
/// `trns` is optional tRNS chunk data for binary transparency:
/// - Grayscale: 2 bytes `[0, gray_value]` (big-endian u16)
/// - RGB: 6 bytes `[0, R, 0, G, 0, B]` (3× big-endian u16)
///
/// For sub-byte grayscale (bit_depth < 8), `pixel_bytes` must contain
/// pre-scaled sample values (0..2^bit_depth), one byte per sample.
/// This function handles bit-packing into rows.
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_truecolor_png(
    pixel_bytes: &[u8],
    width: u32,
    height: u32,
    color_type: u8,
    bit_depth: u8,
    trns: Option<&[u8]>,
    write_meta: &PngWriteMetadata<'_>,
    effort: u32,
    opts: CompressOptions<'_>,
) -> crate::error::Result<Vec<u8>> {
    let w = width as usize;
    let h = height as usize;

    // Sub-byte grayscale path: pack samples and compress
    if color_type == 0 && bit_depth < 8 {
        // pixel_bytes has one byte per sample (pre-scaled to bit_depth range)
        let expected_samples = w * h;
        if pixel_bytes.len() < expected_samples {
            return Err(at!(PngError::InvalidBuffer(alloc::format!(
                "pixel buffer too small: need {expected_samples} samples, got {}",
                pixel_bytes.len()
            ))));
        }
        let packed = pack_all_rows_strided(pixel_bytes, w, h, w, bit_depth, opts.cancel)?;
        let row_bytes = packed_row_bytes(w, bit_depth);

        // No iDOT for sub-byte grayscale: Apple ImageIO's parallel path
        // decodes 1/2/4-bit gray wrong (macOS 27, see
        // docs/IDOT_PARALLEL_PNG.md), while its serial path is fine.
        let seg_req = (0, opts.max_threads, opts.cancel);
        let compressed = compress_filtered(
            &packed,
            row_bytes,
            h,
            RowFormat::INDEXED,
            effort,
            opts,
            None,
        )?;
        let idat = finish_idat(
            compressed,
            row_bytes,
            h,
            RowFormat::INDEXED.bpp,
            effort,
            seg_req,
        )?;

        let trns_size = trns.map_or(0, |t| 12 + t.len());
        let est = 8 + 25 + trns_size + idat.file_len() + 12 + metadata_size_estimate(write_meta);
        let mut out = Vec::with_capacity(est);

        out.extend_from_slice(&PNG_SIGNATURE);

        let mut ihdr = [0u8; 13];
        ihdr[0..4].copy_from_slice(&width.to_be_bytes());
        ihdr[4..8].copy_from_slice(&height.to_be_bytes());
        ihdr[8] = bit_depth;
        ihdr[9] = color_type;
        write_chunk(&mut out, b"IHDR", &ihdr)?;
        write_all_metadata(&mut out, write_meta)?;

        if let Some(trns_data) = trns {
            write_chunk(&mut out, b"tRNS", trns_data)?;
        }

        segments::write_idat(&mut out, &idat)?;
        write_tail_ancillary(&mut out, write_meta)?;
        write_chunk(&mut out, b"IEND", &[])?;

        return Ok(out);
    }

    let channels: usize = match color_type {
        0 => 1, // Grayscale
        2 => 3, // RGB
        4 => 2, // GrayscaleAlpha
        6 => 4, // RGBA
        // `color_type` is always internally derived from a strongly-typed
        // `ColorType`/`OptimalEncoding` enum by every caller in this crate
        // (never a raw caller-supplied byte) — reaching this arm means our own
        // code computed an invalid value, not a caller-request fault.
        _ => {
            return Err(at!(PngError::Internal(
                zencodec::errors::InternalKind::Bug,
                alloc::format!("unsupported PNG color type: {color_type}")
            )));
        }
    };
    let bytes_per_channel = bit_depth as usize / 8;
    let bpp = channels * bytes_per_channel;
    let row_bytes = w * bpp;

    let expected_len = row_bytes * h;
    if pixel_bytes.len() < expected_len {
        return Err(at!(PngError::InvalidBuffer(alloc::format!(
            "pixel buffer too small: need {expected_len}, got {}",
            pixel_bytes.len()
        ))));
    }

    // Effort 0 fast path: write zlib stored blocks directly into the PNG output,
    // avoiding a separate compressed Vec allocation. For 42MB images this
    // eliminates one 42MB allocation + copy.
    if effort == 0 {
        let filtered_row = row_bytes + 1;
        let total_filtered = filtered_row * h;
        let num_blocks = if total_filtered == 0 {
            1
        } else {
            total_filtered.div_ceil(65535)
        };
        let idat_data_len = 2 + 5 * num_blocks + total_filtered + 4; // zlib wrapper

        let trns_size = trns.map_or(0, |t| 12 + t.len());
        let est =
            8 + 25 + trns_size + (12 + idat_data_len) + 12 + metadata_size_estimate(write_meta);
        let mut out = Vec::with_capacity(est);

        out.extend_from_slice(&PNG_SIGNATURE);

        let mut ihdr = [0u8; 13];
        ihdr[0..4].copy_from_slice(&width.to_be_bytes());
        ihdr[4..8].copy_from_slice(&height.to_be_bytes());
        ihdr[8] = bit_depth;
        ihdr[9] = color_type;
        write_chunk(&mut out, b"IHDR", &ihdr)?;
        write_all_metadata(&mut out, write_meta)?;

        if let Some(trns_data) = trns {
            write_chunk(&mut out, b"tRNS", trns_data)?;
        }

        // Write IDAT chunk directly: length + type + inline zlib data + CRC
        out.extend_from_slice(&(idat_data_len as u32).to_be_bytes());
        out.extend_from_slice(b"IDAT");
        let idat_start = out.len(); // CRC covers type + data

        compress::write_zlib_stored_inline(&mut out, &pixel_bytes[..expected_len], row_bytes, h);

        // CRC-32 over "IDAT" + data
        let crc = zenflate::crc32(zenflate::crc32(0, b"IDAT"), &out[idat_start..]);
        out.extend_from_slice(&crc.to_be_bytes());

        write_tail_ancillary(&mut out, write_meta)?;
        write_chunk(&mut out, b"IEND", &[])?;
        return Ok(out);
    }

    // Compress with multi-strategy filter selection
    let idat = compress_idat(
        &pixel_bytes[..expected_len],
        row_bytes,
        h,
        RowFormat::from_png(color_type, bit_depth),
        effort,
        opts,
        None,
    )?;

    // Assemble PNG
    let trns_size = trns.map_or(0, |t| 12 + t.len());
    let est = 8 + 25 + trns_size + idat.file_len() + 12 + metadata_size_estimate(write_meta);
    let mut out = Vec::with_capacity(est);

    out.extend_from_slice(&PNG_SIGNATURE);

    // IHDR
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = bit_depth;
    ihdr[9] = color_type;
    // ihdr[10] = 0 compression method
    // ihdr[11] = 0 filter method
    // ihdr[12] = 0 interlace method
    write_chunk(&mut out, b"IHDR", &ihdr)?;

    // Color metadata and generic metadata (before IDAT)
    write_all_metadata(&mut out, write_meta)?;

    // tRNS chunk (after metadata, before IDAT)
    if let Some(trns_data) = trns {
        write_chunk(&mut out, b"tRNS", trns_data)?;
    }

    // IDAT
    segments::write_idat(&mut out, &idat)?;

    // IEND
    write_tail_ancillary(&mut out, write_meta)?;
    write_chunk(&mut out, b"IEND", &[])?;

    Ok(out)
}

/// Like `write_truecolor_png` but also collects per-phase compression statistics.
#[cfg(feature = "_dev")]
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_truecolor_png_with_stats(
    pixel_bytes: &[u8],
    width: u32,
    height: u32,
    color_type: u8,
    bit_depth: u8,
    trns: Option<&[u8]>,
    write_meta: &PngWriteMetadata<'_>,
    effort: u32,
    opts: CompressOptions<'_>,
    stats: &mut PhaseStats,
) -> crate::error::Result<Vec<u8>> {
    let w = width as usize;
    let h = height as usize;

    // Sub-byte grayscale path
    if color_type == 0 && bit_depth < 8 {
        let expected_samples = w * h;
        if pixel_bytes.len() < expected_samples {
            return Err(at!(PngError::InvalidBuffer(alloc::format!(
                "pixel buffer too small: need {expected_samples} samples, got {}",
                pixel_bytes.len()
            ))));
        }
        let packed = pack_all_rows_strided(pixel_bytes, w, h, w, bit_depth, opts.cancel)?;
        let row_bytes = packed_row_bytes(w, bit_depth);

        // No iDOT for sub-byte grayscale: Apple ImageIO's parallel path
        // decodes 1/2/4-bit gray wrong (macOS 27, see
        // docs/IDOT_PARALLEL_PNG.md), while its serial path is fine.
        let seg_req = (0, opts.max_threads, opts.cancel);
        let compressed = compress_filtered(
            &packed,
            row_bytes,
            h,
            RowFormat::INDEXED,
            effort,
            opts,
            Some(stats),
        )?;
        let idat = finish_idat(
            compressed,
            row_bytes,
            h,
            RowFormat::INDEXED.bpp,
            effort,
            seg_req,
        )?;

        let trns_size = trns.map_or(0, |t| 12 + t.len());
        let est = 8 + 25 + trns_size + idat.file_len() + 12 + metadata_size_estimate(write_meta);
        let mut out = Vec::with_capacity(est);

        out.extend_from_slice(&PNG_SIGNATURE);

        let mut ihdr = [0u8; 13];
        ihdr[0..4].copy_from_slice(&width.to_be_bytes());
        ihdr[4..8].copy_from_slice(&height.to_be_bytes());
        ihdr[8] = bit_depth;
        ihdr[9] = color_type;
        write_chunk(&mut out, b"IHDR", &ihdr)?;
        write_all_metadata(&mut out, write_meta)?;
        if let Some(trns_data) = trns {
            write_chunk(&mut out, b"tRNS", trns_data)?;
        }
        segments::write_idat(&mut out, &idat)?;
        write_tail_ancillary(&mut out, write_meta)?;
        write_chunk(&mut out, b"IEND", &[])?;

        return Ok(out);
    }

    let channels: usize = match color_type {
        0 => 1,
        2 => 3,
        4 => 2,
        6 => 4,
        // `color_type` is always internally derived from a strongly-typed
        // `ColorType`/`OptimalEncoding` enum by every caller in this crate
        // (never a raw caller-supplied byte) — reaching this arm means our own
        // code computed an invalid value, not a caller-request fault.
        _ => {
            return Err(at!(PngError::Internal(
                zencodec::errors::InternalKind::Bug,
                alloc::format!("unsupported PNG color type: {color_type}")
            )));
        }
    };
    let bytes_per_channel = bit_depth as usize / 8;
    let bpp = channels * bytes_per_channel;
    let row_bytes = w * bpp;

    let expected_len = row_bytes * h;
    if pixel_bytes.len() < expected_len {
        return Err(at!(PngError::InvalidBuffer(alloc::format!(
            "pixel buffer too small: need {expected_len}, got {}",
            pixel_bytes.len()
        ))));
    }

    let idat = compress_idat(
        &pixel_bytes[..expected_len],
        row_bytes,
        h,
        RowFormat::from_png(color_type, bit_depth),
        effort,
        opts,
        Some(stats),
    )?;

    let trns_size = trns.map_or(0, |t| 12 + t.len());
    let est = 8 + 25 + trns_size + idat.file_len() + 12 + metadata_size_estimate(write_meta);
    let mut out = Vec::with_capacity(est);

    out.extend_from_slice(&PNG_SIGNATURE);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = bit_depth;
    ihdr[9] = color_type;
    write_chunk(&mut out, b"IHDR", &ihdr)?;

    write_all_metadata(&mut out, write_meta)?;
    if let Some(trns_data) = trns {
        write_chunk(&mut out, b"tRNS", trns_data)?;
    }
    segments::write_idat(&mut out, &idat)?;
    write_tail_ancillary(&mut out, write_meta)?;
    write_chunk(&mut out, b"IEND", &[])?;

    Ok(out)
}

// ---- Bit depth and packing (indexed only) ----

pub(crate) fn select_bit_depth(n_colors: usize) -> u8 {
    if n_colors <= 2 {
        1
    } else if n_colors <= 4 {
        2
    } else if n_colors <= 16 {
        4
    } else {
        8
    }
}

pub(crate) fn packed_row_bytes(width: usize, bit_depth: u8) -> usize {
    match bit_depth {
        8 => width,
        4 => width.div_ceil(2),
        2 => width.div_ceil(4),
        1 => width.div_ceil(8),
        _ => width,
    }
}

/// Validate that every active pixel index in a strided buffer is `< n_colors`,
/// checking cooperative cancellation every 65,536 pixels.
pub(crate) fn validate_palette_indices_strided(
    indices: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    n_colors: usize,
    cancel: &dyn Stop,
) -> crate::error::Result<()> {
    if n_colors >= 256 {
        cancel.check().map_err(|e| at!(PngError::from(e)))?;
        return Ok(());
    }
    let mut checked = 0usize;
    for y in 0..height {
        let row = &indices[y * stride..y * stride + width];
        for chunk in row.chunks(65536) {
            if checked >= 65536 {
                cancel.check().map_err(|e| at!(PngError::from(e)))?;
                checked = 0;
            }
            if let Some(&bad) = chunk.iter().find(|&&i| usize::from(i) >= n_colors) {
                return Err(at!(PngError::InvalidBuffer(alloc::format!(
                    "palette index {bad} out of range for {n_colors}-entry palette"
                ))));
            }
            checked += chunk.len();
        }
    }
    Ok(())
}

/// Pack strided row-major index/gray samples into PNG row bytes with fallible
/// allocation and cooperative cancellation checks.
pub(crate) fn pack_all_rows_strided(
    indices: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    bit_depth: u8,
    cancel: &dyn Stop,
) -> crate::error::Result<Vec<u8>> {
    let row_bytes = packed_row_bytes(width, bit_depth);
    let total_bytes = row_bytes.checked_mul(height).ok_or_else(|| {
        at!(PngError::OutOfMemory(
            "packed image size overflow".to_string()
        ))
    })?;

    if bit_depth == 8 {
        let mut packed = Vec::new();
        packed
            .try_reserve_exact(total_bytes)
            .map_err(|e| at!(PngError::OutOfMemory(e.to_string())))?;
        if stride == width {
            cancel.check().map_err(|e| at!(PngError::from(e)))?;
            packed.extend_from_slice(&indices[..total_bytes]);
        } else {
            let mut copied = 0usize;
            for y in 0..height {
                if copied >= 65536 {
                    cancel.check().map_err(|e| at!(PngError::from(e)))?;
                    copied = 0;
                }
                let src_row = &indices[y * stride..y * stride + width];
                packed.extend_from_slice(src_row);
                copied += width;
            }
        }
        return Ok(packed);
    }

    let mut packed = Vec::new();
    packed
        .try_reserve_exact(total_bytes)
        .map_err(|e| at!(PngError::OutOfMemory(e.to_string())))?;
    packed.resize(total_bytes, 0u8);
    let ppb = 8 / bit_depth as usize;
    let mask = (1u8 << bit_depth) - 1;

    let mut processed = 0usize;
    for y in 0..height {
        if processed >= 65536 {
            cancel.check().map_err(|e| at!(PngError::from(e)))?;
            processed = 0;
        }
        let src_row = &indices[y * stride..y * stride + width];
        let dst_row = &mut packed[y * row_bytes..y * row_bytes + row_bytes];
        for (x, &idx) in src_row.iter().enumerate() {
            let byte_pos = x / ppb;
            let bit_offset = (ppb - 1 - x % ppb) * bit_depth as usize;
            debug_assert!(idx <= mask, "index {idx} exceeds bit depth {bit_depth}");
            dst_row[byte_pos] |= (idx & mask) << bit_offset;
        }
        processed += width;
    }
    Ok(packed)
}

#[cfg(test)]
pub(crate) fn pack_all_rows(
    indices: &[u8],
    width: usize,
    height: usize,
    bit_depth: u8,
) -> crate::error::Result<Vec<u8>> {
    pack_all_rows_strided(
        indices,
        width,
        height,
        width,
        bit_depth,
        &enough::Unstoppable,
    )
}

pub(crate) fn truncate_trns(palette_alpha: Option<&[u8]>) -> Option<Vec<u8>> {
    let alpha = palette_alpha?;
    let last_non_opaque = alpha.iter().rposition(|&a| a != 255)?;
    Some(alpha[..=last_non_opaque].to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use enough::Unstoppable;

    fn default_opts() -> CompressOptions<'static> {
        CompressOptions {
            preserve_transparent_rgb: false,
            parallel: false,
            cancel: &Unstoppable,
            deadline: &Unstoppable,
            remaining_ns: None,
            max_threads: 0,
            decode_segments: 0,
        }
    }

    // ── palette index validation (sweep issue #20) ──────────────────

    /// Out-of-range palette indices were previously silently masked onto
    /// arbitrary palette colors (sub-byte depths) or emitted verbatim past
    /// PLTE (8-bit) — decoder-dependent garbage returned as success.
    #[test]
    fn out_of_range_palette_indices_are_rejected() {
        let meta = PngWriteMetadata::from_metadata(None);
        // 3-color palette -> bit depth 2. Index 5 would silently become
        // color 1 pre-fix.
        let palette = [0u8, 0, 0, 255, 255, 255, 128, 0, 0];
        let indices = [0u8, 1, 2, 5];
        let err = write_indexed_png(&indices, 2, 2, &palette, None, &meta, 1, default_opts());
        let msg = format!("{}", err.expect_err("index 5 must be rejected"));
        assert!(msg.contains("out of range"), "got: {msg}");

        // 8-bit depth path: 300-entry-referencing index emitted verbatim
        // pre-fix (spec-invalid IDAT past PLTE).
        let palette: Vec<u8> = (0..=255u16).flat_map(|i| [i as u8; 3]).collect();
        let mut indices = vec![7u8; 4];
        indices[3] = 255; // valid for 256 colors
        assert!(
            write_indexed_png(
                &indices,
                2,
                2,
                &palette[..17 * 3],
                None,
                &meta,
                1,
                default_opts()
            )
            .is_err(),
            "index 255 with a 17-entry palette must be rejected"
        );

        // Valid indices still encode and roundtrip.
        let ok = write_indexed_png(
            &[0u8, 1, 2, 1],
            2,
            2,
            &palette[..3 * 3],
            None,
            &meta,
            1,
            default_opts(),
        )
        .expect("in-range indices must encode");
        let decoded = crate::PngDecoderConfig::unlimited()
            .decode_request()
            .decode(&ok)
            .expect("must decode");
        assert_eq!((decoded.info.width, decoded.info.height), (2, 2));
    }

    // ── select_bit_depth ────────────────────────────────────────────

    #[test]
    fn select_bit_depth_boundaries() {
        assert_eq!(select_bit_depth(1), 1);
        assert_eq!(select_bit_depth(2), 1);
        assert_eq!(select_bit_depth(3), 2);
        assert_eq!(select_bit_depth(4), 2);
        assert_eq!(select_bit_depth(5), 4);
        assert_eq!(select_bit_depth(16), 4);
        assert_eq!(select_bit_depth(17), 8);
        assert_eq!(select_bit_depth(256), 8);
    }

    // ── packed_row_bytes ────────────────────────────────────────────

    #[test]
    fn packed_row_bytes_all_depths() {
        assert_eq!(packed_row_bytes(8, 8), 8);
        assert_eq!(packed_row_bytes(8, 4), 4);
        assert_eq!(packed_row_bytes(8, 2), 2);
        assert_eq!(packed_row_bytes(8, 1), 1);
        // Non-aligned widths
        assert_eq!(packed_row_bytes(3, 4), 2); // 3 pixels @ 4bpp = 2 bytes
        assert_eq!(packed_row_bytes(5, 2), 2); // 5 pixels @ 2bpp = 2 bytes
        assert_eq!(packed_row_bytes(9, 1), 2); // 9 pixels @ 1bpp = 2 bytes
    }

    // ── pack_all_rows ───────────────────────────────────────────────

    #[test]
    fn pack_8bit_is_identity() {
        let indices = vec![0u8, 1, 2, 3, 4, 5];
        let packed = pack_all_rows(&indices, 3, 2, 8).unwrap();
        assert_eq!(packed, indices);
    }

    #[test]
    fn pack_4bit() {
        // 4 pixels: 0, 15, 3, 12
        let indices = vec![0, 15, 3, 12];
        let packed = pack_all_rows(&indices, 4, 1, 4).unwrap();
        // MSB first: [0<<4|15, 3<<4|12] = [0x0F, 0x3C]
        assert_eq!(packed, vec![0x0F, 0x3C]);
    }

    #[test]
    fn pack_2bit() {
        // 4 pixels: 0, 1, 2, 3
        let indices = vec![0, 1, 2, 3];
        let packed = pack_all_rows(&indices, 4, 1, 2).unwrap();
        // MSB first: 0<<6 | 1<<4 | 2<<2 | 3<<0 = 0b00011011 = 0x1B
        assert_eq!(packed, vec![0x1B]);
    }

    #[test]
    fn pack_1bit() {
        // 8 pixels: alternating 0,1
        let indices = vec![0, 1, 0, 1, 0, 1, 0, 1];
        let packed = pack_all_rows(&indices, 8, 1, 1).unwrap();
        // MSB first: 01010101 = 0x55
        assert_eq!(packed, vec![0x55]);
    }

    // ── truncate_trns ───────────────────────────────────────────────

    #[test]
    fn truncate_trns_none() {
        assert!(truncate_trns(None).is_none());
    }

    #[test]
    fn truncate_trns_all_opaque() {
        assert!(truncate_trns(Some(&[255, 255, 255])).is_none());
    }

    #[test]
    fn truncate_trns_truncates_trailing_opaque() {
        let alpha = [0, 128, 255, 255, 255];
        let result = truncate_trns(Some(&alpha)).unwrap();
        assert_eq!(result, vec![0, 128]);
    }

    #[test]
    fn truncate_trns_single_transparent() {
        let alpha = [0, 255, 255];
        let result = truncate_trns(Some(&alpha)).unwrap();
        assert_eq!(result, vec![0]);
    }

    // ── write_indexed_png error paths ───────────────────────────────

    #[test]
    fn indexed_png_empty_palette_error() {
        let result = write_indexed_png(
            &[0; 4],
            2,
            2,
            &[], // 0 colors
            None,
            &PngWriteMetadata::from_metadata(None),
            1,
            default_opts(),
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("1-256"));
    }

    #[test]
    fn indexed_png_oversized_palette_error() {
        let palette = vec![0u8; 257 * 3]; // 257 colors
        let result = write_indexed_png(
            &[0; 4],
            2,
            2,
            &palette,
            None,
            &PngWriteMetadata::from_metadata(None),
            1,
            default_opts(),
        );
        assert!(result.is_err());
    }

    #[test]
    fn indexed_png_buffer_too_small_error() {
        let palette = vec![0u8; 3]; // 1 color
        let result = write_indexed_png(
            &[0; 2], // too small for 2x2
            2,
            2,
            &palette,
            None,
            &PngWriteMetadata::from_metadata(None),
            1,
            default_opts(),
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("too small"));
    }

    #[test]
    fn indexed_png_valid_roundtrip() {
        let palette = vec![255, 0, 0, 0, 255, 0]; // red, green
        let indices = vec![0, 1, 1, 0];
        let result = write_indexed_png(
            &indices,
            2,
            2,
            &palette,
            None,
            &PngWriteMetadata::from_metadata(None),
            1,
            default_opts(),
        );
        assert!(result.is_ok());
        let png = result.unwrap();
        assert!(png[..8] == [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]);
    }

    // ── write_truecolor_png error paths ─────────────────────────────

    #[test]
    fn truecolor_png_unsupported_color_type() {
        let result = write_truecolor_png(
            &[0; 12],
            2,
            2,
            5, // invalid color type
            8,
            None,
            &PngWriteMetadata::from_metadata(None),
            1,
            default_opts(),
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("unsupported"));
    }

    #[test]
    fn truecolor_png_buffer_too_small() {
        let result = write_truecolor_png(
            &[0; 4], // too small for 2x2 RGB
            2,
            2,
            2, // RGB
            8,
            None,
            &PngWriteMetadata::from_metadata(None),
            1,
            default_opts(),
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("too small"));
    }

    #[test]
    fn truecolor_png_effort_0_store_path() {
        // Effort 0 takes a different fast path (no compression)
        let pixels = vec![128u8; 2 * 2 * 3]; // 2x2 RGB
        let result = write_truecolor_png(
            &pixels,
            2,
            2,
            2, // RGB
            8,
            None,
            &PngWriteMetadata::from_metadata(None),
            0,
            default_opts(),
        );
        let png = result.unwrap();
        // Verify valid PNG signature
        assert!(png[..8] == [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]);
        // Verify it decodes
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&png)
            .unwrap();
        assert_eq!(decoded.info.width, 2);
    }

    #[test]
    fn truecolor_png_16bit_path() {
        let pixels = vec![0u8; 2 * 2 * 6]; // 2x2 RGB16
        let result = write_truecolor_png(
            &pixels,
            2,
            2,
            2,  // RGB
            16, // 16-bit
            None,
            &PngWriteMetadata::from_metadata(None),
            1,
            default_opts(),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn truecolor_png_grayscale_alpha() {
        let pixels = vec![128u8; 2 * 2 * 2]; // 2x2 GrayscaleAlpha
        let result = write_truecolor_png(
            &pixels,
            2,
            2,
            4, // GrayscaleAlpha
            8,
            None,
            &PngWriteMetadata::from_metadata(None),
            1,
            default_opts(),
        );
        assert!(result.is_ok());
    }

    /// Build a 16-bit gray+alpha image (big-endian PNG byte order) whose
    /// alpha values have a zero LOW byte but a non-zero HIGH byte, plus
    /// non-zero gray under fully-transparent alpha. Returns
    /// `(png_bytes, native_endian_expected)`.
    fn ga16_alpha_low_byte_zero_fixture() -> (Vec<(u16, u16)>, Vec<u8>) {
        let alphas = [0x0100u16, 0x8000, 0xFF00, 0x0000, 0xFFFF, 0x00FF];
        let pixels: Vec<(u16, u16)> = (0..32u16)
            .map(|i| {
                let gray = 0x1234u16.wrapping_add(i.wrapping_mul(0x0301));
                (gray, alphas[usize::from(i) % alphas.len()])
            })
            .collect();
        let be: Vec<u8> = pixels
            .iter()
            .flat_map(|&(g, a)| [g.to_be_bytes(), a.to_be_bytes()].concat())
            .collect();
        (pixels, be)
    }

    /// Regression gate: 16-bit gray+alpha rows are 4 bytes per pixel, the
    /// same `bpp` as RGBA8. The transparent-pixel zeroing must key on the
    /// actual pixel layout (RGBA8) and never treat a GA16 pixel
    /// `[G_hi, G_lo, A_hi, A_lo]` as `[R, G, B, A]` — otherwise any pixel
    /// whose alpha low byte is 0 (e.g. alpha 0xFF00) has its gray and alpha
    /// high byte wiped to 0.
    #[test]
    fn truecolor_png_ga16_alpha_low_byte_zero_roundtrips_byte_exact() {
        let (pixels, be) = ga16_alpha_low_byte_zero_fixture();
        let expected: Vec<u8> = pixels
            .iter()
            .flat_map(|&(g, a)| [g.to_ne_bytes(), a.to_ne_bytes()].concat())
            .collect();
        for effort in [1u32, 7, 13] {
            let png = write_truecolor_png(
                &be,
                8,
                4,
                4,  // GrayscaleAlpha
                16, // 16-bit
                None,
                &PngWriteMetadata::from_metadata(None),
                effort,
                default_opts(),
            )
            .unwrap();
            let decoded = crate::PngDecoderConfig::strict()
                .decode_request()
                .decode(&png)
                .unwrap();
            assert_eq!(decoded.info.width, 8);
            let raw = decoded
                .pixels
                .as_view()
                .to_contiguous_bytes()
                .unwrap()
                .into_owned();
            assert_eq!(
                raw, expected,
                "GA16 round-trip is not byte-exact at effort {effort}"
            );
        }
    }

    /// RGBA16 is 8 bytes per pixel so it never matched the old `bpp == 4`
    /// gate; keep it pinned so a future layout change cannot regress it.
    #[test]
    fn truecolor_png_rgba16_alpha_low_byte_zero_roundtrips_byte_exact() {
        let alphas = [0x0100u16, 0x8000, 0xFF00, 0x0000];
        let pixels: Vec<[u16; 4]> = (0..32u16)
            .map(|i| {
                [
                    0x1234u16.wrapping_add(i.wrapping_mul(0x0301)),
                    0x5678u16.wrapping_add(i.wrapping_mul(0x0107)),
                    0x9ABCu16.wrapping_add(i.wrapping_mul(0x0503)),
                    alphas[usize::from(i) % alphas.len()],
                ]
            })
            .collect();
        let be: Vec<u8> = pixels
            .iter()
            .flat_map(|p| p.iter().flat_map(|v| v.to_be_bytes()).collect::<Vec<u8>>())
            .collect();
        let expected: Vec<u8> = pixels
            .iter()
            .flat_map(|p| p.iter().flat_map(|v| v.to_ne_bytes()).collect::<Vec<u8>>())
            .collect();
        for effort in [1u32, 13] {
            let png = write_truecolor_png(
                &be,
                8,
                4,
                6,  // RGBA
                16, // 16-bit
                None,
                &PngWriteMetadata::from_metadata(None),
                effort,
                default_opts(),
            )
            .unwrap();
            let decoded = crate::PngDecoderConfig::strict()
                .decode_request()
                .decode(&png)
                .unwrap();
            let raw = decoded
                .pixels
                .as_view()
                .to_contiguous_bytes()
                .unwrap()
                .into_owned();
            assert_eq!(
                raw, expected,
                "RGBA16 round-trip is not byte-exact at effort {effort}"
            );
        }
    }

    #[test]
    fn truecolor_png_with_trns() {
        let pixels = vec![0u8; 2 * 2 * 3]; // 2x2 RGB
        let trns = [0u8, 0, 0, 0, 0, 0]; // transparent black
        let result = write_truecolor_png(
            &pixels,
            2,
            2,
            2, // RGB
            8,
            Some(&trns),
            &PngWriteMetadata::from_metadata(None),
            1,
            default_opts(),
        );
        assert!(result.is_ok());
    }

    // ── Sub-byte grayscale path ─────────────────────────────────────

    #[test]
    fn subbyte_grayscale_4bit_roundtrip() {
        // Create pixel data with 4-bit values (0-15)
        let pixels: Vec<u8> = (0..16).collect();
        let result = write_truecolor_png(
            &pixels,
            4,
            4,
            0, // Grayscale
            4, // 4-bit
            None,
            &PngWriteMetadata::from_metadata(None),
            1,
            default_opts(),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn subbyte_grayscale_buffer_too_small() {
        let result = write_truecolor_png(
            &[0; 2], // too small for 4x4
            4,
            4,
            0, // Grayscale
            4, // 4-bit
            None,
            &PngWriteMetadata::from_metadata(None),
            1,
            default_opts(),
        );
        assert!(result.is_err());
    }
}
