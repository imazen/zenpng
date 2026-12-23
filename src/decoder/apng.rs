//! APNG frame-by-frame decoding and compositing.

use alloc::borrow::Cow;
#[cfg(test)]
use alloc::vec;
use alloc::vec::Vec;

use enough::Stop;
use zenpixels::{ChannelOrder, PixelBuf, SampleType};

use crate::chunk::PNG_SIGNATURE;
use crate::chunk::ancillary::{FrameControl, PngAncillary};
use crate::chunk::ihdr::Ihdr;
use crate::decode::{PngDecodeConfig, PngWarning};
use crate::error::PngError;
#[allow(unused_imports)]
use whereat::at;

use super::postprocess::{OutputFormat, RowExpander, build_pixel_data};
use super::row::{ChunkSource, unfilter_first_row_from, unfilter_row_from};

// ── Raw frame output ────────────────────────────────────────────────

/// A single decoded APNG subframe (raw pixels, not composited to canvas).
pub(crate) struct RawFrame {
    pub pixels: PixelBuf,
    pub fctl: FrameControl,
}

// ── Chunk scanning helpers ──────────────────────────────────────────

/// Read a chunk header at `pos`, returning (length, chunk_type, data_start, crc_end).
/// Returns None if there's not enough data.
fn read_chunk_header(data: &[u8], pos: usize) -> Option<(usize, [u8; 4], usize, usize)> {
    if pos + 12 > data.len() {
        return None;
    }
    let length = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
    let chunk_type: [u8; 4] = data[pos + 4..pos + 8].try_into().unwrap();
    let data_start = pos + 8;
    let crc_end = data_start.checked_add(length)?.checked_add(4)?;
    if crc_end > data.len() {
        return None;
    }
    Some((length, chunk_type, data_start, crc_end))
}

fn check_sequence(sequence: u32, expected: &mut u64) -> crate::error::Result<()> {
    if u64::from(sequence) != *expected {
        return Err(at!(PngError::Decode(alloc::format!(
            "APNG sequence number {sequence}, expected {expected}"
        ))));
    }
    *expected += 1;
    Ok(())
}

// ── ApngDecoder ─────────────────────────────────────────────────────

/// Captured state of an [`ApngDecoder`] for O(1) resumption.
///
/// Stores all immutable metadata parsed during `new()` plus the mutable scan
/// position. Used by [`PngAnimationFrameDecoder`] to avoid re-scanning from the
/// beginning of the file for each frame.
#[derive(Clone)]
pub(crate) struct ApngDecoderState {
    ihdr: Ihdr,
    ancillary: PngAncillary,
    config: PngDecodeConfig,
    pub num_frames: u32,
    pub num_plays: u32,
    pub current_frame: u32,
    chunk_pos: usize,
    next_sequence: u64,
    default_image_is_frame: bool,
    first_idat_pos: usize,
    frame0_fctl: Option<FrameControl>,
}

/// Stateful APNG frame decoder. Yields one raw subframe per `next_frame()` call.
pub(crate) struct ApngDecoder<'a> {
    file_data: &'a [u8],
    ihdr: Ihdr,
    ancillary: PngAncillary,
    config: PngDecodeConfig,
    pub num_frames: u32,
    pub num_plays: u32,
    current_frame: u32,
    /// Scan position in file (byte offset of next chunk to examine).
    chunk_pos: usize,
    next_sequence: u64,
    /// Whether the default image (IDAT) is frame 0 (fcTL before IDAT).
    default_image_is_frame: bool,
    /// Byte offset of the first IDAT chunk header.
    first_idat_pos: usize,
    /// fcTL for frame 0 (stored when found before IDAT).
    frame0_fctl: Option<FrameControl>,
}

impl<'a> ApngDecoder<'a> {
    /// Create a new APNG decoder from PNG file bytes.
    pub fn new(data: &'a [u8], config: &PngDecodeConfig) -> crate::error::Result<Self> {
        if data.len() < 8 || data[..8] != PNG_SIGNATURE {
            return Err(at!(PngError::NotPng("missing PNG signature".into())));
        }

        // Parse IHDR
        let (_, ihdr_type, ihdr_data_start, ihdr_crc_end) = read_chunk_header(data, 8)
            .ok_or_else(|| at!(PngError::Truncated("truncated IHDR chunk".into())))?;
        if ihdr_type != *b"IHDR" {
            return Err(at!(PngError::Decode("first chunk is not IHDR".into())));
        }
        let ihdr_length = u32::from_be_bytes(data[8..12].try_into().unwrap()) as usize;
        let ihdr = Ihdr::parse_fields(&data[ihdr_data_start..ihdr_data_start + ihdr_length])?;
        // Caller limits first (so an over-cap canvas is `LimitExceeded` on every
        // pointer width), then the platform row-size bound. The canvas is always
        // RGBA8 / RGBA16, whatever the IHDR color type.
        let canvas_bpp: u32 = if ihdr.bit_depth == 16 { 8 } else { 4 };
        config.validate(ihdr.width, ihdr.height, canvas_bpp)?;
        ihdr.check_row_fits_platform()?;

        // Scan pre-IDAT chunks: collect ancillary, find acTL, look for fcTL before IDAT
        let mut ancillary = PngAncillary {
            keep_unknown: config.collect_unknown_chunks,
            ..Default::default()
        };
        let mut pos = ihdr_crc_end;
        let mut first_idat_pos = None;
        let mut frame0_fctl = None;
        let mut default_image_is_frame = false;
        let mut next_sequence = 0;

        while let Some((length, chunk_type, data_start, crc_end)) = read_chunk_header(data, pos) {
            match &chunk_type {
                b"IDAT" => {
                    first_idat_pos = Some(pos);
                    // Resume scanning from after IDAT chunks
                    let mut scan = crc_end;
                    while let Some((_, ct, _, ce)) = read_chunk_header(data, scan) {
                        if ct != *b"IDAT" {
                            break;
                        }
                        scan = ce;
                    }
                    pos = scan;
                    break;
                }
                b"fcTL" => {
                    // fcTL before IDAT means the default image is frame 0
                    let fctl = FrameControl::parse(
                        &data[data_start..data_start + length],
                        ihdr.width,
                        ihdr.height,
                    )?;
                    if frame0_fctl.is_some() {
                        return Err(at!(PngError::Decode(
                            "APNG: duplicate fcTL before IDAT".into()
                        )));
                    }
                    check_sequence(fctl.sequence_number, &mut next_sequence)?;
                    frame0_fctl = Some(fctl);
                    default_image_is_frame = true;
                    pos = crc_end;
                }
                b"IEND" => break,
                b"fdAT" if !config.skip_critical_chunk_crc => {
                    return Err(at!(PngError::Decode("APNG: fdAT before IDAT".into())));
                }
                _ => {
                    let chunk = crate::chunk::ChunkRef {
                        chunk_type,
                        data: &data[data_start..data_start + length],
                    };
                    ancillary.collect(&chunk)?;
                    pos = crc_end;
                }
            }
        }

        let first_idat_pos =
            first_idat_pos.ok_or_else(|| at!(PngError::Decode("no IDAT chunk found".into())))?;

        let (num_frames, num_plays) = ancillary
            .actl
            .ok_or_else(|| at!(PngError::Decode("APNG: no acTL chunk found".into())))?;

        // Validate palette for indexed images
        if ihdr.is_indexed() && ancillary.palette.is_none() {
            return Err(at!(PngError::Decode(
                "indexed color type requires PLTE chunk".into(),
            )));
        }

        Ok(Self {
            file_data: data,
            ihdr,
            ancillary,
            config: config.clone(),
            num_frames,
            num_plays,
            current_frame: 0,
            chunk_pos: pos, // positioned right after IDAT chunks
            next_sequence,
            default_image_is_frame,
            first_idat_pos,
            frame0_fctl,
        })
    }

    /// Create a decoder from previously saved state (O(1), no re-scanning).
    pub fn from_state(data: &'a [u8], state: ApngDecoderState) -> Self {
        Self {
            file_data: data,
            ihdr: state.ihdr,
            ancillary: state.ancillary,
            config: state.config,
            num_frames: state.num_frames,
            num_plays: state.num_plays,
            current_frame: state.current_frame,
            chunk_pos: state.chunk_pos,
            next_sequence: state.next_sequence,
            default_image_is_frame: state.default_image_is_frame,
            first_idat_pos: state.first_idat_pos,
            frame0_fctl: state.frame0_fctl,
        }
    }

    /// Capture the current state for later resumption.
    pub fn save_state(&self) -> ApngDecoderState {
        ApngDecoderState {
            ihdr: self.ihdr,
            ancillary: self.ancillary.clone(),
            config: self.config.clone(),
            num_frames: self.num_frames,
            num_plays: self.num_plays,
            current_frame: self.current_frame,
            chunk_pos: self.chunk_pos,
            next_sequence: self.next_sequence,
            default_image_is_frame: self.default_image_is_frame,
            first_idat_pos: self.first_idat_pos,
            frame0_fctl: self.frame0_fctl,
        }
    }

    /// Decode the next frame. Returns `None` when all frames have been yielded.
    #[cfg(test)]
    pub fn next_frame(&mut self, cancel: &dyn Stop) -> crate::error::Result<Option<RawFrame>> {
        let pulse = how_far::StopOnly::borrowed(cancel);
        self.next_frame_with_pulse(&pulse)
    }

    /// Decode the next frame while reporting row progress and cancellation on `pulse`.
    pub(crate) fn next_frame_with_pulse(
        &mut self,
        pulse: &dyn how_far::Pulse,
    ) -> crate::error::Result<Option<RawFrame>> {
        if self.current_frame >= self.num_frames {
            return Ok(None);
        }

        let frame_idx = self.current_frame;
        self.current_frame += 1;

        if frame_idx == 0 && self.default_image_is_frame {
            // Frame 0 uses IDAT data
            let fctl = self
                .frame0_fctl
                .ok_or_else(|| at!(PngError::Decode("APNG: frame 0 missing fcTL".into())))?;
            let pixels = self.decode_idat_frame(&fctl, pulse)?;
            return Ok(Some(RawFrame { pixels, fctl }));
        }

        let (fctl, first_fdat, frame_end, next_sequence) = self.find_next_fctl_fdat()?;
        let pixels = self.decode_fdat_frame(&fctl, first_fdat, frame_end, pulse)?;
        self.chunk_pos = frame_end;
        self.next_sequence = next_sequence;
        Ok(Some(RawFrame { pixels, fctl }))
    }

    /// Decode frame 0 from IDAT chunks.
    fn decode_idat_frame(
        &self,
        fctl: &FrameControl,
        pulse: &dyn how_far::Pulse,
    ) -> crate::error::Result<PixelBuf> {
        let source = ChunkSource::idat(
            Cow::Borrowed(self.file_data),
            self.first_idat_pos,
            self.config.skip_critical_chunk_crc,
        )?;
        self.decode_frame_from_source(fctl, source, pulse)
    }

    /// Validate frame framing before sending chunk payloads to the inflater.
    fn find_next_fctl_fdat(&self) -> crate::error::Result<(FrameControl, usize, usize, u64)> {
        let data = self.file_data;
        let mut pos = self.chunk_pos;
        let mut next_sequence = self.next_sequence;
        let mut control = None;
        let mut first_fdat = None;

        while let Some((length, chunk_type, data_start, crc_end)) = read_chunk_header(data, pos) {
            let body = &data[data_start..data_start + length];
            match &chunk_type {
                b"IEND" if control.is_none() => {
                    return Err(at!(PngError::Decode(
                        "APNG: reached IEND before finding expected fcTL".into()
                    )));
                }
                b"IEND" => break,
                b"fcTL" if control.is_some() => break,
                b"fcTL" => {
                    let fctl = FrameControl::parse(body, self.ihdr.width, self.ihdr.height)?;
                    check_sequence(fctl.sequence_number, &mut next_sequence)?;
                    control = Some(fctl);
                }
                b"fdAT" => {
                    if control.is_none() {
                        return Err(at!(PngError::Decode(
                            "APNG: fdAT before frame control".into()
                        )));
                    }
                    let sequence = body.first_chunk::<4>().ok_or_else(|| {
                        at!(PngError::Truncated(
                            "short APNG fdAT sequence number".into()
                        ))
                    })?;
                    check_sequence(u32::from_be_bytes(*sequence), &mut next_sequence)?;
                    first_fdat.get_or_insert(pos);
                }
                _ if chunk_type[0] & 0x20 != 0 => {}
                _ => {
                    return Err(at!(PngError::Decode(
                        "unexpected critical chunk in APNG".into()
                    )));
                }
            }
            pos = crc_end;
        }

        let control =
            control.ok_or_else(|| at!(PngError::Decode("APNG: expected frame control".into())))?;
        let first_fdat =
            first_fdat.ok_or_else(|| at!(PngError::Decode("APNG: frame has no fdAT".into())))?;
        Ok((control, first_fdat, pos, next_sequence))
    }

    /// Decode only the validated fdAT chunks within a frame.
    fn decode_fdat_frame(
        &mut self,
        fctl: &FrameControl,
        first_fdat: usize,
        frame_end: usize,
        pulse: &dyn how_far::Pulse,
    ) -> crate::error::Result<PixelBuf> {
        let source = ChunkSource::fdat(
            self.file_data,
            first_fdat,
            frame_end,
            self.config.skip_critical_chunk_crc,
        )
        .map_err(|e| at!(e))?;
        self.decode_frame_from_source(fctl, source, pulse)
    }

    /// Shared frame decode for both IDAT (frame 0) and fdAT subframes.
    ///
    /// When `expander.is_copy()` holds (RGBA8/RGB8/Gray8/GrayAlpha8 without tRNS),
    /// unfilters directly from the inflate window into `all_pixels` with zero
    /// per-row scratch allocations and zero intermediate copies.
    fn decode_frame_from_source(
        &self,
        fctl: &FrameControl,
        source: ChunkSource<'_>,
        pulse: &dyn how_far::Pulse,
    ) -> crate::error::Result<PixelBuf> {
        let frame_ihdr = Ihdr {
            width: fctl.width,
            height: fctl.height,
            bit_depth: self.ihdr.bit_depth,
            color_type: self.ihdr.color_type,
            interlace: 0,
        };

        let stride = frame_ihdr.stride()?;
        let raw_row_bytes = frame_ihdr.raw_row_bytes()?;
        let bpp = frame_ihdr.filter_bpp();

        let capacity = crate::alloc_util::decode_buffer_capacity(stride, frame_ihdr.height)?;
        let mut decompressor = zenflate::StreamDecompressor::zlib(source, capacity)
            .with_skip_checksum(self.config.skip_decompression_checksum);

        let fmt = OutputFormat::from_ihdr(&frame_ihdr, &self.ancillary)?;
        let w = fctl.width as usize;
        let h = fctl.height as usize;
        let pixel_bytes = fmt.channels * fmt.bytes_per_channel;

        // Frame buffer is sized from the (untrusted) fcTL → default fallible;
        // any one-row scratch is bounded by the row width → default infallible.
        // The output row can be far wider than the raw row (1-bit indexed →
        // RGBA8 is 32×): checked on 32-bit.
        let too_large = || {
            at!(PngError::OutOfMemory(
                "APNG frame too large for this platform".into()
            ))
        };
        let out_row_bytes = w.checked_mul(pixel_bytes).ok_or_else(too_large)?;
        let out_total = out_row_bytes.checked_mul(h).ok_or_else(too_large)?;
        let mut all_pixels =
            crate::alloc_util::alloc_zeroed(self.config.alloc_pref, true, out_total)?;
        let expander = RowExpander::new(&frame_ihdr, &self.ancillary)?;

        let observe = pulse.may_report() || pulse.may_stop();
        let row_pace = (h as u64 / 32).clamp(1, 16);
        let mut paced = how_far::Paced::new(pulse, row_pace);

        if expander.is_copy() {
            debug_assert_eq!(out_row_bytes, raw_row_bytes);
            if h > 0 {
                super::row::fill_row(&mut decompressor, stride, 0, pulse)?;
                let peeked = decompressor.peek();
                let res = unfilter_first_row_from(
                    peeked[0],
                    &peeked[1..stride],
                    &mut all_pixels[..raw_row_bytes],
                    bpp,
                );
                decompressor.advance(stride);
                res?;
                if observe {
                    paced.step(1).map_err(|e| at!(PngError::from(e)))?;
                }
            }
            for y in 1..h {
                super::row::fill_row(&mut decompressor, stride, y, pulse)?;
                let peeked = decompressor.peek();
                let (prev_part, cur_part) = all_pixels.split_at_mut(y * raw_row_bytes);
                let prev = &prev_part[(y - 1) * raw_row_bytes..];
                let res = unfilter_row_from(
                    peeked[0],
                    &peeked[1..stride],
                    &mut cur_part[..raw_row_bytes],
                    prev,
                    bpp,
                );
                decompressor.advance(stride);
                res?;
                if observe {
                    paced.step(1).map_err(|e| at!(PngError::from(e)))?;
                }
            }
        } else {
            let mut prev_row =
                crate::alloc_util::alloc_zeroed(self.config.alloc_pref, false, raw_row_bytes)?;
            let mut current_row =
                crate::alloc_util::alloc_zeroed(self.config.alloc_pref, false, raw_row_bytes)?;
            if h > 0 {
                super::row::fill_row(&mut decompressor, stride, 0, pulse)?;
                let peeked = decompressor.peek();
                let res = unfilter_first_row_from(
                    peeked[0],
                    &peeked[1..stride],
                    &mut current_row[..raw_row_bytes],
                    bpp,
                );
                decompressor.advance(stride);
                res?;
                expander.expand(
                    &current_row[..raw_row_bytes],
                    &mut all_pixels[..out_row_bytes],
                );
                core::mem::swap(&mut current_row, &mut prev_row);
                if observe {
                    paced.step(1).map_err(|e| at!(PngError::from(e)))?;
                }
            }
            for y in 1..h {
                super::row::fill_row(&mut decompressor, stride, y, pulse)?;
                let peeked = decompressor.peek();
                let res = unfilter_row_from(
                    peeked[0],
                    &peeked[1..stride],
                    &mut current_row[..raw_row_bytes],
                    &prev_row,
                    bpp,
                );
                decompressor.advance(stride);
                res?;
                let row_off = y * out_row_bytes;
                expander.expand(
                    &current_row[..raw_row_bytes],
                    &mut all_pixels[row_off..row_off + out_row_bytes],
                );
                core::mem::swap(&mut current_row, &mut prev_row);
                if observe {
                    paced.step(1).map_err(|e| at!(PngError::from(e)))?;
                }
            }
        }
        if observe {
            paced.finish().map_err(|e| at!(PngError::from(e)))?;
        }
        super::row::drain_stream(
            &mut decompressor,
            !self.config.skip_decompression_checksum,
            pulse,
        )?;

        build_pixel_data(&frame_ihdr, &self.ancillary, all_pixels, w, h)
    }

    /// Get the IHDR info.
    pub fn ihdr(&self) -> &Ihdr {
        &self.ihdr
    }

    /// Get the ancillary metadata.
    pub fn ancillary(&self) -> &PngAncillary {
        &self.ancillary
    }
}

// ── Compositing ─────────────────────────────────────────────────────

/// The single compositor used by both whole-animation and incremental decode.
pub(crate) struct ApngCompositor {
    canvas: PixelBuf,
    saved_region: Option<SavedRegion>,
    previous: Option<FrameControl>,
    is_16bit: bool,
    alloc_pref: zencodec::resources::AllocPreference,
}

impl ApngCompositor {
    pub(crate) fn new(ihdr: &Ihdr, config: &PngDecodeConfig) -> crate::error::Result<Self> {
        let is_16bit = ihdr.bit_depth == 16;
        config.validate(ihdr.width, ihdr.height, if is_16bit { 8 } else { 4 })?;
        let descriptor = if is_16bit {
            zenpixels::PixelFormat::RGBA16_SRGB
        } else {
            zenpixels::PixelFormat::RGBA8_SRGB
        };
        let canvas = PixelBuf::new(ihdr.width, ihdr.height, descriptor).map_err(|e| {
            e.map_error(|e| PngError::OutOfMemory(e.to_string()))
                .at()
                .at_crate(crate::at_crate_info())
        })?;
        Ok(Self {
            canvas,
            saved_region: None,
            previous: None,
            is_16bit,
            alloc_pref: config.alloc_pref,
        })
    }

    pub(crate) fn render(
        &mut self,
        frame: &RawFrame,
        cancel: &dyn Stop,
    ) -> crate::error::Result<()> {
        cancel.check().map_err(|e| at!(PngError::from(e)))?;
        let width = self.canvas.width() as usize;
        let mut canvas = self.canvas.as_view_mut();
        let (bytes, _) = canvas.as_strided_mut().expect("tight APNG canvas");
        if let Some(previous) = self.previous {
            apply_dispose_op(&previous, bytes, &self.saved_region, width, self.is_16bit);
        }
        self.saved_region = if frame.fctl.dispose_op == 2 {
            Some(save_region(
                &frame.fctl,
                bytes,
                width,
                self.is_16bit,
                self.alloc_pref,
            )?)
        } else {
            None
        };
        composite_frame(
            &frame.fctl,
            &frame.pixels,
            bytes,
            width,
            self.is_16bit,
            cancel,
        )?;
        self.previous = Some(frame.fctl);
        cancel.check().map_err(|e| at!(PngError::from(e)))?;
        Ok(())
    }

    pub(crate) fn canvas(&self) -> &PixelBuf {
        &self.canvas
    }

    pub(crate) fn copy_canvas(&self) -> crate::error::Result<PixelBuf> {
        let mut output = PixelBuf::new(
            self.canvas.width(),
            self.canvas.height(),
            self.canvas.format().clone(),
        )
        .map_err(|e| {
            e.map_error(|e| PngError::OutOfMemory(e.to_string()))
                .at()
                .at_crate(crate::at_crate_info())
        })?;
        output
            .as_view_mut()
            .copy_from(self.canvas.as_view())
            .map_err(crate::error::invalid_buffer)?;
        Ok(output)
    }
}

/// Result of composited APNG decoding.
pub(crate) struct ComposedApng {
    pub frames: Vec<crate::decode::ApngFrame>,
    pub ihdr: Ihdr,
    pub ancillary: PngAncillary,
    pub num_plays: u32,
    pub warnings: Vec<PngWarning>,
}

/// Decode an APNG with full compositing, producing canvas-sized RGBA frames.
///
/// Builds `PixelBuf` directly from the canvas to avoid double-copying.
pub(crate) fn decode_apng_composed(
    data: &[u8],
    config: &PngDecodeConfig,
    cancel: &dyn Stop,
) -> crate::error::Result<ComposedApng> {
    let pulse = how_far::StopOnly::borrowed(cancel);
    decode_apng_composed_with_pulse(data, config, &pulse)
}

pub(crate) fn decode_apng_composed_with_pulse(
    data: &[u8],
    config: &PngDecodeConfig,
    pulse: &dyn how_far::Pulse,
) -> crate::error::Result<ComposedApng> {
    use how_far::{PhaseSpec, Total};
    pulse.check().map_err(|e| at!(PngError::from(e)))?;
    let mut decoder = ApngDecoder::new(data, config)?;
    let mut compositor = ApngCompositor::new(decoder.ihdr(), config)?;
    let num_frames = decoder.num_frames;
    let num_plays = decoder.num_plays;

    let mut frames = Vec::with_capacity((num_frames as usize).min(65536));

    // Track cumulative frame memory. `config.max_memory_bytes` only governs the
    // canvas allocation; without an additional cap, an attacker-crafted APNG
    // with up to 65535 frames at canvas-sized RGBA can request many TiB of
    // heap via `frames.push` (each frame is a full canvas-sized pixel copy).
    // Apply the same `max_memory_bytes` budget to the cumulative `frames` Vec.
    let per_frame_bytes = compositor.canvas().tight_byte_len() as u64;
    let mut total_frame_bytes: u64 = 0;

    crate::error::run_single_stage(
        pulse,
        PhaseSpec::new("apng_decode", 1, Total::Unknown).units("rows"),
        |stage_pulse| -> crate::error::Result<()> {
            while let Some(frame) = decoder.next_frame_with_pulse(stage_pulse)? {
                compositor.render(&frame, stage_pulse)?;

                // Enforce cumulative-frame memory budget BEFORE allocating the next
                // frame's canvas-sized pixel copy.
                if let Some(max_mem) = config.max_memory_bytes {
                    total_frame_bytes = total_frame_bytes.saturating_add(per_frame_bytes);
                    if total_frame_bytes > max_mem {
                        return Err(at!(PngError::LimitExceeded(
                            zencodec::LimitExceeded::Memory {
                                actual: total_frame_bytes,
                                max: max_mem,
                            }
                        )));
                    }
                }

                // Build PixelBuf directly from canvas (single copy, no intermediate Vec)
                let pixels = compositor.copy_canvas()?;
                frames.push(crate::decode::ApngFrame {
                    pixels,
                    frame_info: crate::decode::ApngFrameInfo {
                        delay_num: frame.fctl.delay_num,
                        delay_den: frame.fctl.delay_den,
                    },
                });
            }
            Ok(())
        },
    )?;

    let ihdr = *decoder.ihdr();
    let ancillary = decoder.ancillary().clone();
    let mut warnings = Vec::new();
    if ancillary.invalid_icc_profile {
        warnings.push(PngWarning::InvalidIccProfile);
    }

    Ok(ComposedApng {
        frames,
        ihdr,
        ancillary,
        num_plays,
        warnings,
    })
}

/// Saved frame region for RestorePrevious (only the affected area, not full canvas).
struct SavedRegion {
    data: Vec<u8>,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
}

/// Save only the frame region from the canvas.
///
/// The region can be as large as the whole canvas (a full-canvas frame with
/// `dispose_op = RestorePrevious`), so it follows the canvas allocation policy
/// (default fallible).
fn save_region(
    fctl: &FrameControl,
    canvas: &[u8],
    canvas_w: usize,
    is_16bit: bool,
    alloc_pref: zencodec::resources::AllocPreference,
) -> crate::error::Result<SavedRegion> {
    let bpp = if is_16bit { 8 } else { 4 };
    let x = fctl.x_offset as usize;
    let y = fctl.y_offset as usize;
    let w = fctl.width as usize;
    let h = fctl.height as usize;
    let row_stride = canvas_w * bpp;
    let region_row_bytes = w * bpp;

    // The region lies inside the already-allocated canvas, so this cannot
    // overflow; keep the checked form so the invariant is explicit.
    let region_total = region_row_bytes.checked_mul(h).ok_or_else(|| {
        at!(PngError::OutOfMemory(
            "APNG saved region too large for this platform".into()
        ))
    })?;
    let mut data = crate::alloc_util::vec_with_capacity(alloc_pref, true, region_total)?;
    for row in y..y + h {
        let start = row * row_stride + x * bpp;
        data.extend_from_slice(&canvas[start..start + region_row_bytes]);
    }
    Ok(SavedRegion { data, x, y, w, h })
}

/// Apply dispose_op to the canvas based on the previous frame's fctl.
fn apply_dispose_op(
    fctl: &FrameControl,
    canvas: &mut [u8],
    saved: &Option<SavedRegion>,
    canvas_w: usize,
    is_16bit: bool,
) {
    let bpp = if is_16bit { 8 } else { 4 };

    match fctl.dispose_op {
        0 => {} // NONE: leave canvas as-is
        1 => {
            // BACKGROUND: fill the frame region with transparent black
            let x = fctl.x_offset as usize;
            let y = fctl.y_offset as usize;
            let w = fctl.width as usize;
            let h = fctl.height as usize;
            let row_stride = canvas_w * bpp;

            for row in y..y + h {
                let start = row * row_stride + x * bpp;
                let end = start + w * bpp;
                canvas[start..end].fill(0);
            }
        }
        2 => {
            // PREVIOUS: restore only the saved frame region
            if let Some(saved) = saved {
                let row_stride = canvas_w * bpp;
                let region_row_bytes = saved.w * bpp;
                for row in 0..saved.h {
                    let canvas_start = (saved.y + row) * row_stride + saved.x * bpp;
                    let region_start = row * region_row_bytes;
                    canvas[canvas_start..canvas_start + region_row_bytes].copy_from_slice(
                        &saved.data[region_start..region_start + region_row_bytes],
                    );
                }
            }
        }
        _ => {} // invalid, treat as NONE
    }
}

/// Composite one subframe, converting only one row of scratch at a time.
fn composite_frame(
    fctl: &FrameControl,
    pixels: &PixelBuf,
    canvas: &mut [u8],
    canvas_w: usize,
    is_16bit: bool,
    cancel: &dyn Stop,
) -> crate::error::Result<()> {
    let bpp = if is_16bit { 8 } else { 4 };
    let x = fctl.x_offset as usize;
    let y = fctl.y_offset as usize;
    let width = fctl.width as usize;
    let descriptor = pixels.format();
    let source_16 = match descriptor.layout().sample() {
        SampleType::U8 => false,
        SampleType::U16 => true,
        _ => {
            return Err(at!(PngError::Internal(
                zencodec::errors::InternalKind::Bug,
                "unexpected APNG sample type".into()
            )));
        }
    };
    let channels = match descriptor.layout().order() {
        ChannelOrder::Gray => 1,
        ChannelOrder::GrayAlpha => 2,
        ChannelOrder::Rgb => 3,
        ChannelOrder::Rgba => 4,
        _ => {
            return Err(at!(PngError::Internal(
                zencodec::errors::InternalKind::Bug,
                "unexpected APNG channel layout".into()
            )));
        }
    };
    let direct = channels == 4 && source_16 == is_16bit;
    let mut converted = if direct {
        Vec::new()
    } else {
        crate::alloc_util::vec_with_capacity(
            zencodec::resources::AllocPreference::Fallible,
            true,
            width * bpp,
        )?
    };
    let view = pixels.as_view();
    for row in 0..fctl.height {
        cancel.check().map_err(|e| at!(PngError::from(e)))?;
        let source = view.row(row);
        let rgba = if direct {
            source
        } else {
            converted.clear();
            let source_bpp = channels * if source_16 { 2 } else { 1 };
            for pixel in source.chunks_exact(source_bpp) {
                let sample = |channel: usize| -> u16 {
                    if source_16 {
                        u16::from_ne_bytes([pixel[channel * 2], pixel[channel * 2 + 1]])
                    } else {
                        u16::from(pixel[channel]) * 257
                    }
                };
                let rgba = match channels {
                    1 => [sample(0), sample(0), sample(0), 65535],
                    2 => [sample(0), sample(0), sample(0), sample(1)],
                    3 => [sample(0), sample(1), sample(2), 65535],
                    _ => [sample(0), sample(1), sample(2), sample(3)],
                };
                for value in rgba {
                    if is_16bit {
                        converted.extend_from_slice(&value.to_ne_bytes());
                    } else {
                        converted.push(((u32::from(value) * 255 + 32767) / 65535) as u8);
                    }
                }
            }
            &converted
        };
        let start = ((y + row as usize) * canvas_w + x) * bpp;
        let destination = &mut canvas[start..start + width * bpp];
        if fctl.blend_op == 0 {
            destination.copy_from_slice(rgba);
        } else if is_16bit {
            blend_over_row_16(destination, rgba);
        } else {
            blend_over_row_8(destination, rgba);
        }
    }
    Ok(())
}

/// Per-pixel alpha composite for RGBA8.
/// out_c = fg_c * fg_a / 255 + bg_c * bg_a * (255 - fg_a) / (255*255)
/// Simplified APNG spec formula: out = fg + bg * (255 - fg_a) / 255
#[allow(clippy::manual_checked_ops)]
fn blend_over_row_8(dst: &mut [u8], src: &[u8]) {
    for (dst_px, src_px) in dst
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(src.as_chunks::<4>().0.iter())
    {
        let fg_a = src_px[3] as u32;
        if fg_a == 255 {
            dst_px.copy_from_slice(src_px);
        } else if fg_a == 0 {
            // Fully transparent foreground — leave background unchanged
        } else {
            let bg_a = dst_px[3] as u32;
            let inv_fg_a = 255 - fg_a;

            // APNG spec over operation:
            // out_a = fg_a + bg_a * (255 - fg_a) / 255
            let out_a = fg_a + bg_a * inv_fg_a / 255;
            if out_a == 0 {
                dst_px.fill(0);
            } else {
                // out_c = (fg_c * fg_a + bg_c * bg_a * (255 - fg_a) / 255) / out_a
                for i in 0..3 {
                    let fg_c = src_px[i] as u32;
                    let bg_c = dst_px[i] as u32;
                    let num = fg_c * fg_a + bg_c * bg_a * inv_fg_a / 255;
                    dst_px[i] = (num / out_a).min(255) as u8;
                }
                dst_px[3] = out_a.min(255) as u8;
            }
        }
    }
}

/// Per-pixel alpha composite for RGBA16 (native endian).
#[allow(clippy::manual_checked_ops)]
fn blend_over_row_16(dst: &mut [u8], src: &[u8]) {
    for (dst_px, src_px) in dst
        .as_chunks_mut::<8>()
        .0
        .iter_mut()
        .zip(src.as_chunks::<8>().0.iter())
    {
        let fg_a = u16::from_ne_bytes([src_px[6], src_px[7]]) as u64;
        if fg_a == 65535 {
            dst_px.copy_from_slice(src_px);
        } else if fg_a == 0 {
            // Fully transparent — leave background unchanged
        } else {
            let bg_a = u16::from_ne_bytes([dst_px[6], dst_px[7]]) as u64;
            let inv_fg_a = 65535 - fg_a;
            let out_a = fg_a + bg_a * inv_fg_a / 65535;
            if out_a == 0 {
                dst_px.fill(0);
            } else {
                for i in 0..3 {
                    let off = i * 2;
                    let fg_c = u16::from_ne_bytes([src_px[off], src_px[off + 1]]) as u64;
                    let bg_c = u16::from_ne_bytes([dst_px[off], dst_px[off + 1]]) as u64;
                    let num = fg_c * fg_a + bg_c * bg_a * inv_fg_a / 65535;
                    let val = (num / out_a).min(65535) as u16;
                    dst_px[off..off + 2].copy_from_slice(&val.to_ne_bytes());
                }
                let a_val = out_a.min(65535) as u16;
                dst_px[6..8].copy_from_slice(&a_val.to_ne_bytes());
            }
        }
    }
}

// ── Tests ────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::ancillary::FrameControl;
    use enough::Unstoppable;

    // ── fcTL parsing tests ──────────────────────────────────────────

    #[allow(clippy::too_many_arguments)]
    fn make_fctl_data(
        seq: u32,
        w: u32,
        h: u32,
        x: u32,
        y: u32,
        delay_num: u16,
        delay_den: u16,
        dispose: u8,
        blend: u8,
    ) -> Vec<u8> {
        let mut data = Vec::with_capacity(26);
        data.extend_from_slice(&seq.to_be_bytes());
        data.extend_from_slice(&w.to_be_bytes());
        data.extend_from_slice(&h.to_be_bytes());
        data.extend_from_slice(&x.to_be_bytes());
        data.extend_from_slice(&y.to_be_bytes());
        data.extend_from_slice(&delay_num.to_be_bytes());
        data.extend_from_slice(&delay_den.to_be_bytes());
        data.push(dispose);
        data.push(blend);
        data
    }

    #[test]
    fn fctl_parse_valid() {
        let data = make_fctl_data(0, 100, 100, 0, 0, 1, 10, 0, 0);
        let fctl = FrameControl::parse(&data, 100, 100).unwrap();
        assert_eq!(fctl.width, 100);
        assert_eq!(fctl.height, 100);
        assert_eq!(fctl.x_offset, 0);
        assert_eq!(fctl.y_offset, 0);
        assert_eq!(fctl.delay_num, 1);
        assert_eq!(fctl.delay_den, 10);
        assert_eq!(fctl.dispose_op, 0);
        assert_eq!(fctl.blend_op, 0);
    }

    #[test]
    fn fctl_parse_subframe() {
        let data = make_fctl_data(1, 50, 30, 10, 20, 100, 1000, 1, 1);
        let fctl = FrameControl::parse(&data, 100, 100).unwrap();
        assert_eq!(fctl.width, 50);
        assert_eq!(fctl.height, 30);
        assert_eq!(fctl.x_offset, 10);
        assert_eq!(fctl.y_offset, 20);
        assert_eq!(fctl.dispose_op, 1);
        assert_eq!(fctl.blend_op, 1);
    }

    #[test]
    fn fctl_rejects_wrong_length() {
        let data = vec![0u8; 25]; // too short
        assert!(FrameControl::parse(&data, 100, 100).is_err());

        let data = vec![0u8; 27]; // too long
        assert!(FrameControl::parse(&data, 100, 100).is_err());
    }

    #[test]
    fn fctl_rejects_zero_dimensions() {
        let data = make_fctl_data(0, 0, 100, 0, 0, 1, 10, 0, 0);
        assert!(FrameControl::parse(&data, 100, 100).is_err());

        let data = make_fctl_data(0, 100, 0, 0, 0, 1, 10, 0, 0);
        assert!(FrameControl::parse(&data, 100, 100).is_err());
    }

    #[test]
    fn fctl_rejects_out_of_bounds() {
        // x_offset + width > canvas_width
        let data = make_fctl_data(0, 50, 50, 60, 0, 1, 10, 0, 0);
        assert!(FrameControl::parse(&data, 100, 100).is_err());

        // y_offset + height > canvas_height
        let data = make_fctl_data(0, 50, 50, 0, 60, 1, 10, 0, 0);
        assert!(FrameControl::parse(&data, 100, 100).is_err());
    }

    #[test]
    fn fctl_rejects_invalid_dispose_blend() {
        let data = make_fctl_data(0, 100, 100, 0, 0, 1, 10, 3, 0);
        assert!(FrameControl::parse(&data, 100, 100).is_err());

        let data = make_fctl_data(0, 100, 100, 0, 0, 1, 10, 0, 2);
        assert!(FrameControl::parse(&data, 100, 100).is_err());
    }

    #[test]
    fn fctl_delay_ms_calculation() {
        let data = make_fctl_data(0, 10, 10, 0, 0, 1, 10, 0, 0);
        let fctl = FrameControl::parse(&data, 10, 10).unwrap();
        assert_eq!(fctl.delay_ms(), 100); // 1/10 sec = 100ms

        let data = make_fctl_data(0, 10, 10, 0, 0, 5, 100, 0, 0);
        let fctl = FrameControl::parse(&data, 10, 10).unwrap();
        assert_eq!(fctl.delay_ms(), 50); // 5/100 sec = 50ms

        // delay_den=0 should be treated as 100
        let data = make_fctl_data(0, 10, 10, 0, 0, 3, 0, 0, 0);
        let fctl = FrameControl::parse(&data, 10, 10).unwrap();
        assert_eq!(fctl.delay_ms(), 30); // 3/100 sec = 30ms
    }

    // ── Blend tests ─────────────────────────────────────────────────

    #[test]
    fn blend_over_opaque_fg_replaces() {
        let mut dst = vec![100, 200, 50, 128]; // semi-transparent bg
        let src = vec![255, 0, 0, 255]; // opaque red
        blend_over_row_8(&mut dst, &src);
        assert_eq!(dst, vec![255, 0, 0, 255]);
    }

    #[test]
    fn blend_over_transparent_fg_preserves() {
        let mut dst = vec![100, 200, 50, 255]; // opaque bg
        let src = vec![0, 0, 0, 0]; // fully transparent fg
        blend_over_row_8(&mut dst, &src);
        assert_eq!(dst, vec![100, 200, 50, 255]);
    }

    #[test]
    fn blend_over_semi_transparent() {
        let mut dst = vec![0, 0, 0, 255]; // opaque black bg
        let src = vec![255, 0, 0, 128]; // semi-transparent red
        blend_over_row_8(&mut dst, &src);
        // Result should be some shade of dark red
        assert!(dst[0] > 100); // red channel present
        assert!(dst[1] < 10); // green ~0
        assert!(dst[2] < 10); // blue ~0
        assert!(dst[3] == 255); // fully opaque result
    }

    // ── Non-animated PNG via decode_apng ─────────────────────────────

    #[test]
    fn decode_apng_non_animated_returns_one_frame() {
        // Create a simple non-animated PNG
        let img = imgref::ImgVec::new(
            vec![
                rgb::Rgba::<u8> {
                    r: 255,
                    g: 0,
                    b: 0,
                    a: 255,
                };
                4
            ],
            2,
            2,
        );
        let encoded = crate::encode::encode_rgba8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            None,
            &crate::encode::EncodeConfig::default(),
            &Unstoppable,
            &Unstoppable,
        )
        .unwrap();

        let result =
            crate::decode::decode_apng(&encoded, &PngDecodeConfig::none(), &Unstoppable).unwrap();

        assert_eq!(result.frames.len(), 1);
        assert_eq!(result.info.width, 2);
        assert_eq!(result.info.height, 2);
        assert!(!result.info.sequence.is_animation());
        assert_eq!(result.num_plays, 0);
    }

    // ── APNG corpus tests ───────────────────────────────────────────

    #[cfg(not(target_arch = "wasm32"))]
    fn apng_corpus_dir() -> std::path::PathBuf {
        match std::env::var_os("ZENPNG_CODEC_CORPUS") {
            Some(root) => std::path::PathBuf::from(root).join("apng-conformance"),
            None => codec_corpus::Corpus::new()
                .expect("initialize codec corpus")
                .github_repo("imazen/codec-corpus", "apng-conformance", "v1.1.0")
                .expect("fetch pinned APNG conformance set"),
        }
    }

    /// Decode the valid APNG corpus and verify frame counts.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn apng_corpus_decode_no_panics() {
        let apng_dir = apng_corpus_dir().join("valid");
        let mut tested = 0u32;
        let mut failures = Vec::new();

        for entry in std::fs::read_dir(&apng_dir).expect("open selected APNG corpus") {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("png") {
                continue;
            }

            let filename = path.file_name().unwrap().to_str().unwrap().to_string();
            let data = std::fs::read(&path).expect("read selected APNG");
            let probe = crate::decode::probe(&data).expect("probe valid APNG");
            assert!(probe.sequence.is_animation(), "{path:?}");

            let expected_frames = probe.sequence.count().unwrap_or(0);

            // Decode via decode_apng
            match crate::decode::decode_apng(&data, &PngDecodeConfig::none(), &Unstoppable) {
                Ok(result) => {
                    if result.frames.len() as u32 != expected_frames {
                        failures.push(alloc::format!(
                            "{}: frame count mismatch: got {}, expected {}",
                            filename,
                            result.frames.len(),
                            expected_frames
                        ));
                    } else {
                        tested += 1;
                    }
                }
                Err(e) => {
                    failures.push(alloc::format!("{filename}: {e}"));
                }
            }
        }

        eprintln!(
            "APNG corpus: {} decoded ok, {} failures",
            tested,
            failures.len()
        );
        if !failures.is_empty() {
            for f in &failures[..failures.len().min(20)] {
                eprintln!("  FAIL: {}", f);
            }
            panic!(
                "{} APNG corpus decode failures (showing first 20)",
                failures.len()
            );
        }
        assert!(
            tested >= 10,
            "expected at least 10 APNG files, found {}",
            tested
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn apng_corpus_frame_comparison() {
        let dir = apng_corpus_dir();
        let bad_sequence = std::fs::read(dir.join("invalid/bad_sequence.png"))
            .expect("read invalid APNG sequence case");
        let error =
            crate::decode::decode_apng(&bad_sequence, &PngDecodeConfig::strict(), &Unstoppable)
                .expect_err("bad APNG sequence accepted");
        assert!(error.to_string().contains("sequence"), "{error}");
        let mut tested = 0;
        for folder in ["valid", "edge"] {
            let mut paths = std::fs::read_dir(dir.join(folder))
                .expect("open selected APNG corpus directory")
                .map(|entry| entry.expect("read APNG corpus entry").path())
                .filter(|p| p.extension().is_some_and(|ext| ext == "png"))
                .collect::<Vec<_>>();
            paths.sort_unstable();
            for path in paths {
                let data = std::fs::read(&path).expect("read selected APNG corpus file");
                compare_composed_frames(&data, &path);
                tested += 1;
            }
        }
        assert!(
            tested >= 10,
            "expected at least 10 APNG cases, tested {tested}"
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn compare_composed_frames(data: &[u8], path: &std::path::Path) {
        use png::{BlendOp, DisposeOp};

        let mut reference = png::Decoder::new(std::io::Cursor::new(data));
        reference.set_transformations(png::Transformations::EXPAND);
        let mut reader = reference.read_info().expect("reference APNG header");
        let width = reader.info().width as usize;
        let height = reader.info().height as usize;
        let frame_count = reader
            .info()
            .animation_control
            .expect("APNG control")
            .num_frames;
        let bit_depth = reader.output_color_type().1;
        let max = if bit_depth == png::BitDepth::Sixteen {
            65_535
        } else {
            255
        };
        let mut canvas = vec![[0u64; 4]; width * height];
        let mut raw = vec![0; reader.output_buffer_size().expect("APNG output size")];
        if reader.info().frame_control.is_none() {
            reader.next_frame(&mut raw).expect("excluded default image");
        }

        let config = PngDecodeConfig::strict();
        let mut native = ApngDecoder::new(data, &config).expect("native APNG header");
        let mut compositor = ApngCompositor::new(native.ihdr(), &config).expect("native canvas");
        assert_eq!(native.num_frames, frame_count, "{path:?}");
        for frame_index in 0..frame_count {
            let info = reader.next_frame(&mut raw).expect("reference APNG frame");
            let fc = reader
                .info()
                .frame_control
                .expect("reference frame control");
            let sample_bytes = if max == 255 { 1 } else { 2 };
            let stride = info.color_type.samples() * sample_bytes;
            let frame_width = fc.width as usize;
            let x = fc.x_offset as usize;
            let y = fc.y_offset as usize;
            let indices = (y..y + fc.height as usize)
                .flat_map(|row| (row * width + x)..(row * width + x + frame_width));
            let saved = if fc.dispose_op == DisposeOp::Previous {
                indices.clone().map(|i| canvas[i]).collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            for (i, bytes) in indices
                .clone()
                .zip(raw[..info.buffer_size()].chunks_exact(stride))
            {
                let mut samples = bytes.chunks_exact(sample_bytes).map(|sample| {
                    if sample_bytes == 1 {
                        u64::from(sample[0])
                    } else {
                        u64::from(u16::from_be_bytes([sample[0], sample[1]]))
                    }
                });
                let first = samples.next().unwrap();
                let src = match info.color_type {
                    png::ColorType::Grayscale => [first, first, first, max],
                    png::ColorType::GrayscaleAlpha => {
                        [first, first, first, samples.next().unwrap()]
                    }
                    png::ColorType::Rgb => {
                        [first, samples.next().unwrap(), samples.next().unwrap(), max]
                    }
                    png::ColorType::Rgba => [
                        first,
                        samples.next().unwrap(),
                        samples.next().unwrap(),
                        samples.next().unwrap(),
                    ],
                    png::ColorType::Indexed => panic!("reference palette was not expanded"),
                };
                let dst = canvas[i];
                canvas[i] = if fc.blend_op == BlendOp::Source || src[3] == max {
                    src
                } else if src[3] == 0 {
                    dst
                } else {
                    let remaining = max - src[3];
                    let alpha = src[3] + dst[3] * remaining / max;
                    let over = |channel| {
                        (src[channel] * src[3] + dst[channel] * dst[3] * remaining / max) / alpha
                    };
                    [over(0).min(max), over(1).min(max), over(2).min(max), alpha]
                };
            }
            let frame = native
                .next_frame(&Unstoppable)
                .expect("native APNG frame")
                .expect("native frame count");
            compositor
                .render(&frame, &Unstoppable)
                .expect("composite native APNG frame");
            let native_canvas = compositor.canvas();
            for (row, expected) in canvas.chunks_exact(width).enumerate() {
                let bytes = native_canvas.row(row as u32);
                assert_eq!(bytes.len(), width * 4 * sample_bytes, "{path:?}");
                for (sample, (&value, encoded)) in expected
                    .iter()
                    .flatten()
                    .zip(bytes.chunks_exact(sample_bytes))
                    .enumerate()
                {
                    let got = if sample_bytes == 1 {
                        u64::from(encoded[0])
                    } else {
                        u64::from(u16::from_ne_bytes([encoded[0], encoded[1]]))
                    };
                    assert_eq!(
                        got, value,
                        "{path:?} frame {frame_index}, row {row}, sample {sample}"
                    );
                }
            }
            match fc.dispose_op {
                DisposeOp::None => {}
                DisposeOp::Background => indices.for_each(|i| canvas[i] = [0; 4]),
                DisposeOp::Previous => indices
                    .zip(saved)
                    .for_each(|(i, previous)| canvas[i] = previous),
            }
        }
        assert!(
            native.next_frame(&Unstoppable).unwrap().is_none(),
            "{path:?}"
        );
    }
}
