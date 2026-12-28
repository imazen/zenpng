//! Streaming row decoder: IDAT source and row-by-row decompression + unfilter.

use alloc::borrow::Cow;
use alloc::vec::Vec;

use zenflate::crc32;

use crate::chunk::ancillary::PngAncillary;
use crate::chunk::ihdr::Ihdr;
use crate::chunk::{ChunkIter, ChunkRef};
use crate::error::PngError;
#[allow(unused_imports)]
use whereat::at;

use super::postprocess::output_bytes_per_pixel;

// ── ChunkSource — InputSource for IDAT / fdAT chunks ────────────────

/// Which chunk run this source feeds: the image IDAT stream or one APNG
/// frame's fdAT run. Only the tag, the per-chunk payload offset and the
/// error literals differ, so `mode` is consulted solely on cold error paths;
/// the hot `fill_buf` loop reads the resolved `tag`/`payload_off` fields and
/// carries no mode branch beyond the `end_pos` compare IDAT always had.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ChunkMode {
    Idat,
    Fdat,
}

impl ChunkMode {
    fn tag(self) -> [u8; 4] {
        match self {
            Self::Idat => *b"IDAT",
            Self::Fdat => *b"fdAT",
        }
    }

    /// Payload offset past the chunk header (fdAT leads with a 4-byte
    /// sequence number that is skipped to reach the deflate payload).
    fn payload_off(self) -> usize {
        match self {
            Self::Idat => 0,
            Self::Fdat => 4,
        }
    }

    fn err_truncated(self, what: &'static str) -> PngError {
        PngError::Truncated(match (self, what) {
            (Self::Idat, "header") => "truncated IDAT chunk header (length)".into(),
            (Self::Idat, "data") => "truncated IDAT chunk data".into(),
            (Self::Idat, "crc") => "truncated IDAT chunk CRC".into(),
            (Self::Idat, "chunk") => "truncated IDAT chunk".into(),
            (Self::Fdat, "header") => "truncated fdAT chunk header (length)".into(),
            (Self::Fdat, "data") => "truncated fdAT chunk data".into(),
            (Self::Fdat, "crc") => "truncated fdAT chunk CRC".into(),
            (Self::Fdat, "chunk") => "truncated fdAT chunk".into(),
            _ => unreachable!(),
        })
    }

    fn err_overflow(self) -> PngError {
        PngError::Decode(match self {
            Self::Idat => "IDAT chunk length overflow".into(),
            Self::Fdat => "fdAT chunk length overflow".into(),
        })
    }

    fn err_crc_mismatch(self) -> PngError {
        PngError::Decode(match self {
            Self::Idat => "CRC mismatch in IDAT chunk".into(),
            Self::Fdat => "CRC mismatch in fdAT chunk".into(),
        })
    }
}

/// Streams raw IDAT or fdAT chunk payload bytes to `StreamDecompressor`.
/// Walks chunks in the file without collecting chunk data into a Vec.
pub(crate) struct ChunkSource<'a> {
    /// Full PNG file bytes (borrowed or owned).
    data: Cow<'a, [u8]>,
    /// Byte offset of the next chunk header to check.
    chunk_pos: usize,
    /// Range (start, end) into `data` for remaining payload bytes in the
    /// current chunk (past the 4-byte fdAT sequence number for fdAT).
    current_range: (usize, usize),
    /// True when we've seen a non-`tag` chunk after the tag run.
    done: bool,
    /// Whether to skip CRC validation on tag chunks.
    skip_crc: bool,
    /// Stop before the chunk whose header starts at or after this offset
    /// (`usize::MAX` = the whole run). Used to feed one `iDOT` segment.
    end_pos: usize,
    /// Chunk type this source consumes, resolved at construction.
    tag: [u8; 4],
    /// Payload offset past the chunk header, resolved at construction.
    payload_off: usize,
    /// Which chunk kind this is — consulted only for error literals.
    mode: ChunkMode,
}

impl<'a> ChunkSource<'a> {
    /// Borrow the full PNG file data stored in this source.
    pub fn file_data(&self) -> &[u8] {
        &self.data
    }

    /// Create a new IDAT source positioned at the first IDAT chunk.
    /// `first_idat_pos` is the byte offset of the first IDAT chunk header.
    /// When `skip_crc` is true, IDAT CRC mismatches are tolerated.
    pub fn idat(
        data: Cow<'a, [u8]>,
        first_idat_pos: usize,
        skip_crc: bool,
    ) -> Result<Self, PngError> {
        Self::new(data, first_idat_pos, usize::MAX, skip_crc, ChunkMode::Idat)
    }

    /// Like [`idat`](Self::idat), but stops before the IDAT chunk whose
    /// header is at `end_pos` — one segment of an `iDOT` table.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn idat_bounded(
        data: Cow<'a, [u8]>,
        first_idat_pos: usize,
        end_pos: usize,
        skip_crc: bool,
    ) -> Result<Self, PngError> {
        Self::new(data, first_idat_pos, end_pos, skip_crc, ChunkMode::Idat)
    }

    /// Read fdAT payloads within one validated APNG frame.
    pub fn fdat(
        data: &'a [u8],
        first_fdat_pos: usize,
        frame_end: usize,
        skip_crc: bool,
    ) -> Result<Self, PngError> {
        Self::new(
            Cow::Borrowed(data),
            first_fdat_pos,
            frame_end,
            skip_crc,
            ChunkMode::Fdat,
        )
    }

    /// Parse the first chunk. The IDAT path comes from ChunkIter, which has
    /// already validated its type and CRC.
    fn new(
        data: Cow<'a, [u8]>,
        first_pos: usize,
        end_pos: usize,
        skip_crc: bool,
        mode: ChunkMode,
    ) -> Result<Self, PngError> {
        let length_bytes: [u8; 4] = data
            .get(first_pos..first_pos + 4)
            .ok_or_else(|| mode.err_truncated("header"))?
            .try_into()
            .unwrap(); // infallible: slice is exactly 4 bytes
        let length = u32::from_be_bytes(length_bytes) as usize;
        let data_start = first_pos + 8; // skip length + type
        let data_end = data_start
            .checked_add(length)
            .ok_or_else(|| mode.err_overflow())?;
        let next_pos = data_end.checked_add(4).ok_or_else(|| mode.err_overflow())?; // skip CRC

        if data_end > data.len() {
            return Err(mode.err_truncated("data"));
        }
        if next_pos > data.len() {
            return Err(mode.err_truncated("crc"));
        }

        if mode == ChunkMode::Fdat {
            if data.get(first_pos + 4..data_start) != Some(b"fdAT") || length < 4 {
                return Err(PngError::Decode("APNG: invalid first fdAT".into()));
            }
            if !skip_crc {
                let stored = u32::from_be_bytes(data[data_end..next_pos].try_into().unwrap());
                if stored != crc32(crc32(0, b"fdAT"), &data[data_start..data_end]) {
                    return Err(mode.err_crc_mismatch());
                }
            }
        }

        let payload_start = data_start + mode.payload_off();
        Ok(Self {
            data,
            chunk_pos: next_pos,
            current_range: (payload_start.min(data_end), data_end),
            done: false,
            skip_crc,
            end_pos,
            tag: mode.tag(),
            payload_off: mode.payload_off(),
            mode,
        })
    }
}

impl zenflate::InputSource for ChunkSource<'_> {
    type Error = PngError;

    fn fill_buf(&mut self) -> Result<&[u8], PngError> {
        let (start, end) = self.current_range;
        if start < end {
            return Ok(&self.data[start..end]);
        }
        if self.done {
            return Ok(&[]);
        }

        // Advance to next chunk
        loop {
            if self.chunk_pos >= self.end_pos {
                self.done = true;
                return Ok(&[]);
            }
            if self.chunk_pos + 12 > self.data.len() {
                self.done = true;
                return Ok(&[]);
            }

            let length = u32::from_be_bytes(
                self.data[self.chunk_pos..self.chunk_pos + 4]
                    .try_into()
                    .unwrap(),
            ) as usize;
            let chunk_type: [u8; 4] = self.data[self.chunk_pos + 4..self.chunk_pos + 8]
                .try_into()
                .unwrap();
            let data_start = self.chunk_pos + 8;
            let Some(data_end) = data_start.checked_add(length) else {
                return Err(self.mode.err_overflow());
            };
            let Some(crc_end) = data_end.checked_add(4) else {
                return Err(self.mode.err_overflow());
            };

            if crc_end > self.data.len() {
                return Err(self.mode.err_truncated("chunk"));
            }

            if chunk_type != self.tag {
                if self.mode == ChunkMode::Fdat {
                    // The frame scan already checked these intervening chunks.
                    self.chunk_pos = crc_end;
                    continue;
                }
                // Not a tag chunk — we're done with this tag run
                self.done = true;
                return Ok(&[]);
            }

            // Validate CRC (skip computation entirely when skip_crc is set)
            if !self.skip_crc {
                let stored_crc =
                    u32::from_be_bytes(self.data[data_end..crc_end].try_into().unwrap());
                let computed_crc = crc32(crc32(0, &chunk_type), &self.data[data_start..data_end]);
                if stored_crc != computed_crc {
                    return Err(self.mode.err_crc_mismatch());
                }
            }

            // Skip the per-chunk payload offset (fdAT's 4-byte sequence
            // number; 0 for IDAT) to reach deflate data.
            let payload_start = data_start + self.payload_off;
            self.current_range = (payload_start.min(data_end), data_end);
            self.chunk_pos = crc_end;

            let (start, end) = self.current_range;
            if start < end {
                return Ok(&self.data[start..end]);
            }
            // Empty payload — skip and try next
        }
    }

    fn consume(&mut self, n: usize) {
        self.current_range.0 += n;
    }
}

/// Fill `d` until one filtered row (`stride` bytes: filter byte + data) is
/// available. A stream that ends first is `Truncated` ("image data ends at
/// row `y`") for every decode path, so callers report it identically.
pub(crate) fn fill_row<S: zenflate::InputSource>(
    d: &mut zenflate::StreamDecompressor<S>,
    stride: usize,
    y: usize,
    pulse: &dyn how_far::Pulse,
) -> crate::error::Result<()>
where
    S::Error: core::fmt::Debug,
{
    while d.peek().len() < stride {
        if d.is_done() {
            return Err(at!(PngError::Truncated(alloc::format!(
                "image data ends at row {y}"
            ))));
        }
        d.fill_with_pulse(pulse).map_err(|e| match e {
            zenflate::StreamError::Decompress(zenflate::DecompressionError::Stopped(reason)) => {
                at!(PngError::from(reason))
            }
            other => at!(PngError::Decode(alloc::format!(
                "decompression error: {other:?}"
            ))),
        })?;
    }
    Ok(())
}

/// Read a zlib stream to its end, discarding output (see
/// [`RowDecoder::finish_stream`]). A missing footer is tolerated only
/// with checksum verification disabled. Malformed DEFLATE or input errors
/// fail regardless of which fill encounters them.
pub(crate) fn drain_stream<S: zenflate::InputSource>(
    d: &mut zenflate::StreamDecompressor<S>,
    strict: bool,
    pulse: &dyn how_far::Pulse,
) -> crate::error::Result<()>
where
    S::Error: core::fmt::Debug,
{
    while !d.is_done() {
        match d.fill_with_pulse(pulse) {
            Ok(out) => {
                let n = out.len();
                d.advance(n);
                if n == 0 && !d.is_done() {
                    match d.fill_with_pulse(pulse) {
                        Ok(o) if !o.is_empty() => {}
                        Err(zenflate::StreamError::Decompress(
                            zenflate::DecompressionError::Stopped(reason),
                        )) => return Err(at!(PngError::from(reason))),
                        _ => {
                            // No progress and not finished: the stream ends early.
                            if strict {
                                return Err(at!(PngError::Decode(
                                    "zlib stream ends before its checksum".into()
                                )));
                            }
                            return Ok(());
                        }
                    }
                }
            }
            Err(zenflate::StreamError::Decompress(zenflate::DecompressionError::Stopped(
                reason,
            ))) => return Err(at!(PngError::from(reason))),
            Err(e) => {
                return Err(at!(PngError::Decode(alloc::format!(
                    "decompression error after the last row: {e:?}"
                ))));
            }
        }
    }
    Ok(())
}

// ── Unfilter ────────────────────────────────────────────────────────

/// Apply inverse filter to a row in-place given the previous (unfiltered) row.
#[inline]
pub(crate) fn unfilter_row(
    filter_type: u8,
    row: &mut [u8],
    prev: &[u8],
    bpp: usize,
) -> crate::error::Result<()> {
    crate::simd::unfilter_row(filter_type, row, prev, bpp)
}

/// Fused out-of-place inverse filter: reads filtered bytes from `src` and writes
/// unfiltered bytes directly to `dst` without an intermediate row copy.
#[inline]
pub(crate) fn unfilter_row_from(
    filter_type: u8,
    src: &[u8],
    dst: &mut [u8],
    prev: &[u8],
    bpp: usize,
) -> crate::error::Result<()> {
    crate::simd::unfilter_row_from(filter_type, src, dst, prev, bpp)
}

/// Apply inverse filter to row 0 in-place (implicit all-zero predecessor).
#[inline]
pub(crate) fn unfilter_first_row(
    filter_type: u8,
    row: &mut [u8],
    bpp: usize,
) -> crate::error::Result<()> {
    crate::simd::unfilter_first_row(filter_type, row, bpp)
}

/// Fused out-of-place inverse filter for row 0 (implicit all-zero predecessor).
#[inline]
pub(crate) fn unfilter_first_row_from(
    filter_type: u8,
    src: &[u8],
    dst: &mut [u8],
    bpp: usize,
) -> crate::error::Result<()> {
    crate::simd::unfilter_first_row_from(filter_type, src, dst, bpp)
}

// ── Parsed PNG header (pre-IDAT) ────────────────────────────────────

/// Parsed pre-IDAT PNG header, metadata, limits validation, and optional `iDOT`
/// segment table. Built without allocating a [`zenflate::StreamDecompressor`]
/// so stored-block, `iDOT` parallel, and single-IDAT one-shot paths avoid the
/// ~320 KiB streaming decompressor allocation entirely.
pub(crate) struct ParsedHeader {
    pub ihdr: Ihdr,
    pub ancillary: PngAncillary,
    pub first_idat_pos: usize,
    pub stride: usize,
    pub bpp: usize,
    pub chunk_warnings: Vec<crate::decode::PngWarning>,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub idot: Option<alloc::vec::Vec<super::idot::IdotSegment>>,
}

/// Parse the PNG signature, IHDR, and all pre-IDAT chunks, validate limits and
/// palette presence, and statically validate any `iDOT` table.
pub(crate) fn parse_header(
    data: &[u8],
    config: &crate::decode::PngDecoderConfig,
) -> crate::error::Result<ParsedHeader> {
    // Validate signature
    if data.len() < 8 || data[..8] != crate::chunk::PNG_SIGNATURE {
        return Err(at!(PngError::NotPng("missing PNG signature".into())));
    }

    let mut chunks = ChunkIter::new_with_config(data, config.skip_critical_chunk_crc);

    // First chunk must be IHDR
    let ihdr_chunk = chunks
        .next()
        .ok_or_else(|| at!(PngError::Truncated("empty PNG (no chunks)".into())))??;
    if ihdr_chunk.chunk_type != *b"IHDR" {
        return Err(at!(PngError::Decode("first chunk is not IHDR".into())));
    }
    // Platform row-size check deferred until after `config.validate` below,
    // so an over-cap image reports `LimitExceeded` on every pointer width.
    let ihdr = Ihdr::parse_fields(ihdr_chunk.data)?;

    // Collect pre-IDAT ancillary chunks
    let mut ancillary = PngAncillary {
        keep_unknown: config.collect_unknown_chunks,
        ..Default::default()
    };
    let mut first_idat_pos = None;
    // (chunk position, data range) of the iDOT chunk; a second iDOT
    // makes the table ambiguous, so it is dropped (`Some(None)`).
    let mut idot_chunk: Option<Option<(usize, usize, usize)>> = None;

    while let Some(chunk_result) = chunks.next() {
        let chunk = chunk_result?;
        if chunk.chunk_type == *b"iDOT" {
            let pos = chunks.pos() - 12 - chunk.data.len();
            idot_chunk = Some(match idot_chunk {
                None => Some((pos, pos + 8, pos + 8 + chunk.data.len())),
                Some(_) => None,
            });
            continue;
        }
        if chunk.chunk_type == *b"IEND" {
            break;
        }
        if chunk.chunk_type == *b"IDAT" {
            // Record position of the IDAT chunk header
            // The iterator has advanced past this chunk, so back-calculate:
            // current pos = end of this chunk, header was at pos - 12 - data.len()
            first_idat_pos = Some(chunks.pos() - 12 - chunk.data.len());
            break;
        }
        ancillary.collect(&chunk)?;
    }

    // Collect warnings from chunk CRC validation
    let mut chunk_warnings = chunks.warnings;
    if ancillary.invalid_icc_profile {
        chunk_warnings.push(crate::decode::PngWarning::InvalidIccProfile);
    }

    let first_idat_pos =
        first_idat_pos.ok_or_else(|| at!(PngError::Decode("no IDAT chunk found".into())))?;

    // Validate palette for indexed images
    if ihdr.is_indexed() && ancillary.palette.is_none() {
        return Err(at!(PngError::Decode(
            "indexed color type requires PLTE chunk".into(),
        )));
    }

    // Apply limits
    let output_bpp = output_bytes_per_pixel(&ihdr, &ancillary) as u32;
    config.validate(ihdr.width, ihdr.height, output_bpp)?;
    ihdr.check_row_fits_platform()?;

    let stride = ihdr.stride()?;
    let bpp = ihdr.filter_bpp();

    let idot = match idot_chunk {
        Some(Some((pos, ds, de))) => {
            super::idot::validate(data, pos, &data[ds..de], &ihdr, first_idat_pos)
        }
        _ => None,
    };

    Ok(ParsedHeader {
        ihdr,
        ancillary,
        first_idat_pos,
        stride,
        bpp,
        chunk_warnings,
        idot,
    })
}

/// Scan past the IDAT run and collect late post-IDAT ancillary chunks and total
/// compressed payload bytes (`IDAT` + `fdAT`).
pub(crate) fn finish_metadata_from_data(
    data: &[u8],
    first_idat_pos: usize,
    ancillary: &mut PngAncillary,
    skip_crc: bool,
    warnings: &mut Vec<crate::decode::PngWarning>,
) {
    let mut pos = first_idat_pos;
    let mut idat_bytes: u64 = 0;

    // Skip all IDAT chunks (and sum their payload sizes for source-encoding
    // analysis — zero extra cost since we're walking them anyway).
    while pos + 12 <= data.len() {
        let length = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
        let chunk_type: [u8; 4] = data[pos + 4..pos + 8].try_into().unwrap();
        let Some(crc_end) = (pos + 8).checked_add(length).and_then(|v| v.checked_add(4)) else {
            ancillary.idat_bytes = idat_bytes;
            return;
        };
        if crc_end > data.len() {
            ancillary.idat_bytes = idat_bytes;
            return;
        }
        if chunk_type != *b"IDAT" {
            break;
        }
        idat_bytes = idat_bytes.saturating_add(length as u64);
        pos = crc_end;
    }

    // Now collect post-IDAT chunks (and continue summing fdAT bytes
    // for APNG so `compressed_data_size` matches `detect::probe`).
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
        if !skip_crc && chunk_type[0] & 0x20 != 0 {
            let stored = u32::from_be_bytes(data[data_end..crc_end].try_into().unwrap());
            if stored != crc32(crc32(0, &chunk_type), chunk_data) {
                warnings.push(crate::decode::PngWarning::AncillaryCrcMismatch {
                    chunk_type,
                    offset: pos,
                });
                pos = crc_end;
                continue;
            }
        }
        ancillary.collect_late(&ChunkRef {
            chunk_type,
            data: chunk_data,
        });
        pos = crc_end;
    }
    ancillary.idat_bytes = idat_bytes;
}

// ── RowDecoder ──────────────────────────────────────────────────────

/// Streaming PNG row decoder. Reads IDAT chunks through `StreamDecompressor`,
/// unfilters each scanline, and yields raw (unfiltered) row data.
pub(crate) struct RowDecoder<'a> {
    /// Boxed: zenflate's decoder keeps its Huffman tables inline (~10 KiB),
    /// and every move of `RowDecoder` would copy them (55K instructions of
    /// memcpy per 64 px decode, 2026-10-07 callgrind).
    decompressor: Box<zenflate::StreamDecompressor<ChunkSource<'a>>>,
    ihdr: Ihdr,
    ancillary: PngAncillary,

    /// Byte offset of the first IDAT chunk header.
    first_idat_pos: usize,

    prev_row: Vec<u8>,
    current_row: Vec<u8>,
    rows_yielded: u32,
    stride: usize,
    bpp: usize,

    /// Warnings collected from chunk CRC validation.
    chunk_warnings: Vec<crate::decode::PngWarning>,

    /// Adler-32 is verified (strict decoding).
    verify_checksum: bool,
}

impl<'a> RowDecoder<'a> {
    /// Create a new RowDecoder from PNG file bytes, setting
    /// `ChecksumPolicy::Ignore` when `config.skip_decompression_checksum` is
    /// true (for callers like `zencodec` / `decode_into_*` that do not
    /// surface `PngWarning::DecompressionChecksumSkipped`).
    pub(crate) fn new_ignore_warnings(
        data: Cow<'a, [u8]>,
        config: &crate::decode::PngDecoderConfig,
    ) -> crate::error::Result<Self> {
        let parsed = parse_header(&data, config)?;
        Self::from_parsed(data, parsed, config, true)
    }

    /// Construct a streaming [`RowDecoder`] from an already-parsed header.
    pub(crate) fn from_parsed(
        data: Cow<'a, [u8]>,
        parsed: ParsedHeader,
        config: &crate::decode::PngDecoderConfig,
        ignore_warnings: bool,
    ) -> crate::error::Result<Self> {
        // Inflate buffer: at least two rows (checked: `stride * 2` wrapped on
        // 32-bit for a max-width gray8 IHDR, stride == 2^31), and large enough
        // that zenflate's lookback compaction stays rare.
        let capacity =
            crate::alloc_util::decode_buffer_capacity(parsed.stride, parsed.ihdr.height)?;

        let checksum_policy = if !config.skip_decompression_checksum {
            zenflate::ChecksumPolicy::Verify
        } else if ignore_warnings {
            zenflate::ChecksumPolicy::Ignore
        } else {
            zenflate::ChecksumPolicy::Report
        };

        // Create IDAT source and decompressor — data is moved into ChunkSource
        let source =
            ChunkSource::idat(data, parsed.first_idat_pos, config.skip_critical_chunk_crc)?;
        let decompressor = Box::new(
            zenflate::StreamDecompressor::zlib(source, capacity).with_checksum(checksum_policy),
        );

        Ok(Self {
            decompressor,
            ihdr: parsed.ihdr,
            ancillary: parsed.ancillary,
            first_idat_pos: parsed.first_idat_pos,
            prev_row: Vec::new(),
            current_row: Vec::new(),
            rows_yielded: 0,
            stride: parsed.stride,
            bpp: parsed.bpp,
            chunk_warnings: parsed.chunk_warnings,
            verify_checksum: !config.skip_decompression_checksum,
        })
    }

    /// Get the IHDR info.
    pub fn ihdr(&self) -> &Ihdr {
        &self.ihdr
    }

    /// Get the ancillary metadata.
    pub fn ancillary(&self) -> &PngAncillary {
        &self.ancillary
    }

    /// Mutable ancillary metadata: final info construction moves the
    /// opt-in unknown-chunk list out instead of cloning it.
    pub(crate) fn ancillary_mut(&mut self) -> &mut PngAncillary {
        &mut self.ancillary
    }

    /// Yield the next unfiltered raw row while forwarding `pulse` into inflate.
    pub(crate) fn next_raw_row_with_pulse(
        &mut self,
        pulse: &dyn how_far::Pulse,
    ) -> Option<crate::error::Result<&[u8]>> {
        if self.rows_yielded >= self.ihdr.height {
            return None;
        }

        if let Err(e) = self.fill_stride(pulse) {
            return Some(Err(e));
        }

        let raw_row_bytes = self.stride - 1;
        if self.prev_row.len() != raw_row_bytes {
            self.prev_row.resize(raw_row_bytes, 0);
            self.current_row.resize(raw_row_bytes, 0);
        }

        let peeked = self.decompressor.peek();
        let filter_byte = peeked[0];

        // Fused copy + unfilter directly from decompressor buffer into current_row
        let res = unfilter_row_from(
            filter_byte,
            &peeked[1..self.stride],
            &mut self.current_row[..raw_row_bytes],
            &self.prev_row,
            self.bpp,
        );
        self.decompressor.advance(self.stride);
        if let Err(e) = res {
            return Some(Err(e));
        }

        // Swap current and prev
        core::mem::swap(&mut self.current_row, &mut self.prev_row);
        self.rows_yielded += 1;

        Some(Ok(&self.prev_row[..raw_row_bytes]))
    }

    /// Unfilter the next row directly into `dest`, using caller-provided `prev`.
    ///
    /// The caller owns both buffers — typically `prev` is the previous row in
    /// the output buffer (via `split_at_mut`), eliminating the prev_row copy.
    /// For row 0, pass a zeroed slice.
    /// Copy the next filtered row (filter byte + data, [`stride`](Self::stride)
    /// bytes) into `dest` without unfiltering it, for a consumer that
    /// unfilters on another thread.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn next_filtered_row(
        &mut self,
        dest: &mut [u8],
        pulse: &dyn how_far::Pulse,
    ) -> Option<crate::error::Result<()>> {
        if self.rows_yielded >= self.ihdr.height {
            return None;
        }
        if let Err(e) = self.fill_stride(pulse) {
            return Some(Err(e));
        }
        dest[..self.stride].copy_from_slice(&self.decompressor.peek()[..self.stride]);
        self.decompressor.advance(self.stride);
        self.rows_yielded += 1;
        Some(Ok(()))
    }

    /// Filtered row length: filter byte + raw row bytes.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn stride(&self) -> usize {
        self.stride
    }

    /// Bytes per complete pixel, as the unfilter step uses it.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn bpp(&self) -> usize {
        self.bpp
    }

    /// Unfilter row 0 directly into `dest` without allocating a zero predecessor row.
    pub(crate) fn next_first_raw_row_direct_with_pulse(
        &mut self,
        dest: &mut [u8],
        pulse: &dyn how_far::Pulse,
    ) -> Option<crate::error::Result<()>> {
        if self.rows_yielded >= self.ihdr.height {
            return None;
        }

        if let Err(e) = self.fill_stride(pulse) {
            return Some(Err(e));
        }

        let peeked = self.decompressor.peek();
        let filter_byte = peeked[0];
        let raw_row_bytes = self.stride - 1;

        let res = unfilter_first_row_from(
            filter_byte,
            &peeked[1..self.stride],
            &mut dest[..raw_row_bytes],
            self.bpp,
        );
        self.decompressor.advance(self.stride);
        if let Err(e) = res {
            return Some(Err(e));
        }

        self.rows_yielded += 1;
        Some(Ok(()))
    }

    pub(crate) fn next_raw_row_direct_with_pulse(
        &mut self,
        dest: &mut [u8],
        prev: &[u8],
        pulse: &dyn how_far::Pulse,
    ) -> Option<crate::error::Result<()>> {
        if self.rows_yielded >= self.ihdr.height {
            return None;
        }

        if let Err(e) = self.fill_stride(pulse) {
            return Some(Err(e));
        }

        let peeked = self.decompressor.peek();
        let filter_byte = peeked[0];
        let raw_row_bytes = self.stride - 1;

        // Single-pass fused unfilter: decompressor → dest using caller's prev slice
        let res = unfilter_row_from(
            filter_byte,
            &peeked[1..self.stride],
            &mut dest[..raw_row_bytes],
            prev,
            self.bpp,
        );
        self.decompressor.advance(self.stride);
        if let Err(e) = res {
            return Some(Err(e));
        }

        self.rows_yielded += 1;
        Some(Ok(()))
    }

    /// Fill the decompressor until the next row's stride is available.
    fn fill_stride(&mut self, pulse: &dyn how_far::Pulse) -> crate::error::Result<()> {
        fill_row(
            &mut self.decompressor,
            self.stride,
            self.rows_yielded as usize,
            pulse,
        )
    }

    /// After the last row: read the rest of the zlib stream so its Adler-32
    /// footer is checked. Rows are complete before the stream is, so without
    /// this the footer was only checked when the last buffer fill happened to
    /// reach it. When the checksum is verified (strict), a mismatch, a missing
    /// footer is an error. Malformed DEFLATE fails even when checksum errors
    /// are tolerated.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn finish_stream(&mut self) -> crate::error::Result<()> {
        self.finish_stream_with_pulse(&how_far::NoPulse)
    }

    pub(crate) fn finish_stream_with_pulse(
        &mut self,
        pulse: &dyn how_far::Pulse,
    ) -> crate::error::Result<()> {
        drain_stream(&mut self.decompressor, self.verify_checksum, pulse)
    }

    /// After all rows consumed, parse post-IDAT chunks for late metadata.
    pub fn finish_metadata(&mut self) {
        let data: &[u8] = self.decompressor.source_ref().file_data();
        finish_metadata_from_data(
            data,
            self.first_idat_pos,
            &mut self.ancillary,
            self.decompressor.source_ref().skip_crc,
            &mut self.chunk_warnings,
        );
    }

    /// Consume the reader and return its ancillary metadata (after `finish_metadata`).
    pub(crate) fn into_ancillary(self) -> PngAncillary {
        self.ancillary
    }

    /// Collect decode-related warnings (chunk CRC skips, decompression checksum).
    pub fn collect_decode_warnings(&self) -> Vec<crate::decode::PngWarning> {
        let mut warnings = self.chunk_warnings.clone();
        if self.decompressor.checksum_matched() == Some(false) {
            warnings.push(crate::decode::PngWarning::DecompressionChecksumSkipped);
        }
        warnings
    }
}
