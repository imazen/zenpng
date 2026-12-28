//! Adam7 interlacing support.

use alloc::borrow::Cow;
use alloc::vec;
use alloc::vec::Vec;

use how_far::{Paced, PhaseSpec, Pulse, Total};

use crate::chunk::ancillary::PngAncillary;
use crate::chunk::ihdr::Ihdr;
use crate::chunk::{ChunkIter, ChunkRef, PNG_SIGNATURE};
use crate::error::PngError;
#[allow(unused_imports)]
use whereat::at;

use super::postprocess::{OutputFormat, RowExpander};
use super::row::{ChunkSource, unfilter_row_from};

// ── Adam7 interlacing ───────────────────────────────────────────────

/// Adam7 pass parameters: (x_offset, y_offset, x_step, y_step).
const ADAM7_PASSES: [(usize, usize, usize, usize); 7] = [
    (0, 0, 8, 8), // pass 1
    (4, 0, 8, 8), // pass 2
    (0, 4, 4, 8), // pass 3
    (2, 0, 4, 4), // pass 4
    (0, 2, 2, 4), // pass 5
    (1, 0, 2, 2), // pass 6
    (0, 1, 1, 2), // pass 7
];

/// Compute dimensions of an Adam7 sub-image for a given pass.
fn adam7_pass_size(width: u32, height: u32, pass: usize) -> (u32, u32) {
    let (x_off, y_off, x_step, y_step) = ADAM7_PASSES[pass];
    let w = if width as usize > x_off {
        (width as usize - x_off).div_ceil(x_step)
    } else {
        0
    };
    let h = if height as usize > y_off {
        (height as usize - y_off).div_ceil(y_step)
    } else {
        0
    };
    (w as u32, h as u32)
}

/// Decode an interlaced PNG: decompress all 7 passes, unfilter, scatter to final image,
/// then return the assembled pixel rows and decode warnings.
#[allow(clippy::type_complexity)]
pub(crate) fn decode_interlaced(
    data: &'_ [u8],
    config: &crate::decode::PngDecoderConfig,
    pulse: &dyn Pulse,
) -> Result<
    (
        Ihdr,
        PngAncillary,
        Vec<u8>,
        OutputFormat,
        Vec<crate::decode::PngWarning>,
    ),
    whereat::At<PngError>,
> {
    pulse.check().map_err(|e| at!(PngError::from(e)))?;
    // Validate signature
    if data.len() < 8 || data[..8] != PNG_SIGNATURE {
        return Err(at!(PngError::NotPng("missing PNG signature".into())));
    }

    let mut chunks = ChunkIter::new_with_config(data, config.skip_critical_chunk_crc);

    // Parse IHDR
    let ihdr_chunk = chunks
        .next()
        .ok_or_else(|| at!(PngError::Truncated("empty PNG".into())))??;
    if ihdr_chunk.chunk_type != *b"IHDR" {
        return Err(at!(PngError::Decode("first chunk is not IHDR".into())));
    }
    // Platform row-size check deferred until after `config.validate` below,
    // so an over-cap image reports `LimitExceeded` on every pointer width.
    let ihdr = Ihdr::parse_fields(ihdr_chunk.data)?;

    // Collect pre-IDAT metadata
    let mut ancillary = PngAncillary {
        keep_unknown: config.collect_unknown_chunks,
        ..Default::default()
    };
    let mut first_idat_pos = None;
    for chunk_result in &mut chunks {
        let chunk = chunk_result?;
        if chunk.chunk_type == *b"IDAT" {
            first_idat_pos = Some(chunks.pos() - 12 - chunk.data.len());
            break;
        }
        ancillary.collect(&chunk)?;
    }

    // Collect warnings from chunk CRC validation
    let mut decode_warnings = chunks.warnings;

    let first_idat_pos =
        first_idat_pos.ok_or_else(|| at!(PngError::Decode("no IDAT chunk found".into())))?;

    if ihdr.is_indexed() && ancillary.palette.is_none() {
        return Err(at!(PngError::Decode(
            "indexed color type requires PLTE chunk".into(),
        )));
    }

    let fmt = OutputFormat::from_ihdr(&ihdr, &ancillary)?;

    let out_bpp = (fmt.channels * fmt.bytes_per_channel) as u32;
    config.validate(ihdr.width, ihdr.height, out_bpp)?;
    ihdr.check_row_fits_platform()?;

    let bpp = ihdr.filter_bpp();
    let width = ihdr.width;
    let height = ihdr.height;

    // Allocate final output image. Sized from the (untrusted) IHDR
    // dimensions → default fallible. The output row can be far wider than the
    // raw row (1-bit indexed → RGBA8 is 32×), so it gets its own checked math.
    let too_large = || {
        at!(PngError::OutOfMemory(
            "image too large for this platform".into()
        ))
    };
    let out_row_bytes = (width as usize)
        .checked_mul(fmt.channels * fmt.bytes_per_channel)
        .ok_or_else(too_large)?;
    let final_total = out_row_bytes
        .checked_mul(height as usize)
        .ok_or_else(too_large)?;
    let mut final_pixels = crate::alloc_util::alloc_zeroed(config.alloc_pref(), true, final_total)?;

    // Create IDAT source and decompressor.
    // The capacity must be at least as large as the widest pass stride,
    // otherwise the fill loop cannot accumulate a full row and spins forever.
    // Pass 7 (x_step=1) gives the widest rows: full image width.
    let max_pass_stride = ihdr.stride()?; // 1 + raw_row_bytes for full width
    let capacity = crate::alloc_util::decode_buffer_capacity(max_pass_stride, height)?;
    let source = ChunkSource::idat(
        Cow::Borrowed(data),
        first_idat_pos,
        config.skip_critical_chunk_crc,
    )?;
    let mut decompressor = zenflate::StreamDecompressor::zlib(source, capacity)
        .with_skip_checksum(config.skip_decompression_checksum);

    let total_pass_rows: u64 = (0..ADAM7_PASSES.len())
        .map(|pass| {
            let (pw, ph) = adam7_pass_size(width, height, pass);
            if pw == 0 || ph == 0 { 0 } else { u64::from(ph) }
        })
        .sum();
    let row_pace = (total_pass_rows / 32).clamp(1, 16);
    crate::error::run_single_stage(
        pulse,
        PhaseSpec::new("interlace", 1, Total::Exact(total_pass_rows)),
        |stage_pulse| -> crate::error::Result<()> {
            let observe = stage_pulse.may_report() || stage_pulse.may_stop();
            let mut paced = Paced::new(stage_pulse, row_pace);
            // Process each Adam7 pass
            for (pass, &(x_off, y_off, x_step, y_step)) in ADAM7_PASSES.iter().enumerate() {
                let (pw, ph) = adam7_pass_size(width, height, pass);
                if pw == 0 || ph == 0 {
                    continue;
                }

                // Compute stride for this sub-image
                let bits_per_row = pw as usize * ihdr.channels() * ihdr.bit_depth as usize;
                let raw_row_bytes = bits_per_row.div_ceil(8);
                let pass_stride = 1 + raw_row_bytes;

                let mut prev_row = vec![0u8; raw_row_bytes];
                let mut current_row = vec![0u8; raw_row_bytes];
                // One expander per pass (its rows are `pw` pixels wide).
                let sub_ihdr = Ihdr {
                    width: pw,
                    height: ph,
                    ..ihdr
                };
                let expander = RowExpander::new(&sub_ihdr, &ancillary)?;
                let mut row_buf = vec![0u8; expander.out_row_bytes()];
                let pixel_bytes = fmt.channels * fmt.bytes_per_channel;

                for pass_y in 0..ph as usize {
                    super::row::fill_row(
                        &mut decompressor,
                        pass_stride,
                        y_off + pass_y * y_step,
                        stage_pulse,
                    )?;

                    let peeked = decompressor.peek();
                    let filter_byte = peeked[0];
                    let res = if pass_y == 0 {
                        super::row::unfilter_first_row_from(
                            filter_byte,
                            &peeked[1..pass_stride],
                            &mut current_row[..raw_row_bytes],
                            bpp,
                        )
                    } else {
                        unfilter_row_from(
                            filter_byte,
                            &peeked[1..pass_stride],
                            &mut current_row[..raw_row_bytes],
                            &prev_row,
                            bpp,
                        )
                    };
                    decompressor.advance(pass_stride);
                    res?;

                    expander.expand(&current_row[..raw_row_bytes], &mut row_buf);

                    // Scatter the pass's pixels to their final positions.
                    let dest_y = y_off + pass_y * y_step;
                    if dest_y < height as usize {
                        let dst_row =
                            &mut final_pixels[dest_y * out_row_bytes..(dest_y + 1) * out_row_bytes];
                        for (px, src) in row_buf.chunks_exact(pixel_bytes).enumerate() {
                            let at = (x_off + px * x_step) * pixel_bytes;
                            if let Some(dst) = dst_row.get_mut(at..at + pixel_bytes) {
                                dst.copy_from_slice(src);
                            }
                        }
                    }

                    core::mem::swap(&mut current_row, &mut prev_row);
                    if observe {
                        paced.step(1).map_err(|e| at!(PngError::from(e)))?;
                    }
                }
            }
            if observe {
                paced.finish().map_err(|e| at!(PngError::from(e)))?;
            }

            // Verify the zlib footer (strict) or note a mismatch (default).
            super::row::drain_stream(
                &mut decompressor,
                !config.skip_decompression_checksum,
                stage_pulse,
            )?;
            Ok(())
        },
    )?;

    // Collect post-IDAT metadata: scan forward from first_idat_pos, skip IDATs
    {
        let mut pos = first_idat_pos;
        let mut idat_bytes: u64 = 0;
        // Skip IDAT chunks (and sum their payload sizes — zero extra cost since
        // we're walking them anyway).
        while pos + 12 <= data.len() {
            let length = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
            let chunk_type: [u8; 4] = data[pos + 4..pos + 8].try_into().unwrap();
            let Some(crc_end) = (pos + 8).checked_add(length).and_then(|v| v.checked_add(4)) else {
                break;
            };
            if crc_end > data.len() {
                break;
            }
            if chunk_type != *b"IDAT" {
                break;
            }
            idat_bytes = idat_bytes.saturating_add(length as u64);
            pos = crc_end;
        }
        // Collect late metadata (and continue summing fdAT bytes for APNG
        // so `compressed_data_size` matches `detect::probe`).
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
            if chunk_type == *b"IEND" {
                break;
            }
            if chunk_type == *b"fdAT" {
                idat_bytes = idat_bytes.saturating_add(length as u64);
            }
            let chunk_data = &data[data_start..data_end];
            ancillary.collect_late(&ChunkRef {
                chunk_type,
                data: chunk_data,
            });
            pos = crc_end;
        }
        ancillary.idat_bytes = idat_bytes;
    }

    // Collect decompressor warnings
    if decompressor.checksum_matched() == Some(false) {
        decode_warnings.push(crate::decode::PngWarning::DecompressionChecksumSkipped);
    }

    Ok((ihdr, ancillary, final_pixels, fmt, decode_warnings))
}
