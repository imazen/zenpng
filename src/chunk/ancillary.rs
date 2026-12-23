//! Ancillary PNG chunk metadata collection.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use zenflate::Unstoppable;

use super::ChunkRef;
use crate::decode::{PngBackground, PngTime, SignificantBits, TextChunk};
use crate::error::PngError;
#[allow(unused_imports)]
use whereat::at;

// ── fcTL frame control ──────────────────────────────────────────────

/// Parsed fcTL (frame control) chunk for APNG.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FrameControl {
    #[allow(dead_code)]
    pub sequence_number: u32,
    pub width: u32,
    pub height: u32,
    pub x_offset: u32,
    pub y_offset: u32,
    pub delay_num: u16,
    pub delay_den: u16,
    pub dispose_op: u8,
    pub blend_op: u8,
}

impl FrameControl {
    /// Parse from 26-byte fcTL chunk data.
    /// Validates dimensions fit within the canvas defined by `canvas_width` × `canvas_height`.
    pub fn parse(data: &[u8], canvas_width: u32, canvas_height: u32) -> crate::error::Result<Self> {
        if data.len() != 26 {
            return Err(at!(PngError::Decode(alloc::format!(
                "fcTL chunk is {} bytes, expected 26",
                data.len()
            ))));
        }

        let sequence_number = u32::from_be_bytes(data[0..4].try_into().unwrap());
        let width = u32::from_be_bytes(data[4..8].try_into().unwrap());
        let height = u32::from_be_bytes(data[8..12].try_into().unwrap());
        let x_offset = u32::from_be_bytes(data[12..16].try_into().unwrap());
        let y_offset = u32::from_be_bytes(data[16..20].try_into().unwrap());
        let delay_num = u16::from_be_bytes(data[20..22].try_into().unwrap());
        let delay_den = u16::from_be_bytes(data[22..24].try_into().unwrap());
        let dispose_op = data[24];
        let blend_op = data[25];

        if width == 0 || height == 0 {
            return Err(at!(PngError::Decode("fcTL: zero frame dimension".into())));
        }
        if x_offset.checked_add(width).is_none_or(|v| v > canvas_width) {
            return Err(at!(PngError::Decode(alloc::format!(
                "fcTL: x_offset({x_offset}) + width({width}) exceeds canvas width({canvas_width})"
            ))));
        }
        if y_offset
            .checked_add(height)
            .is_none_or(|v| v > canvas_height)
        {
            return Err(at!(PngError::Decode(alloc::format!(
                "fcTL: y_offset({y_offset}) + height({height}) exceeds canvas height({canvas_height})"
            ))));
        }
        if dispose_op > 2 {
            return Err(at!(PngError::Decode(alloc::format!(
                "fcTL: invalid dispose_op {dispose_op}"
            ))));
        }
        if blend_op > 1 {
            return Err(at!(PngError::Decode(alloc::format!(
                "fcTL: invalid blend_op {blend_op}"
            ))));
        }

        Ok(Self {
            sequence_number,
            width,
            height,
            x_offset,
            y_offset,
            delay_num,
            delay_den,
            dispose_op,
            blend_op,
        })
    }

    /// Frame delay in milliseconds.
    /// Per APNG spec, if delay_den is 0 it is treated as 100.
    #[cfg(test)]
    pub fn delay_ms(&self) -> u32 {
        let den = if self.delay_den == 0 {
            100
        } else {
            self.delay_den as u32
        };
        (self.delay_num as u32 * 1000 + den / 2) / den
    }
}

/// Maximum number of text chunks (tEXt + zTXt + iTXt) we accumulate before
/// silently dropping further chunks. PNG/APNG files in the wild hold a handful
/// of `Software`/`Comment`/`Description` entries; an attacker can stuff a small
/// PNG with millions of zTXt chunks (each ~30 bytes) where every chunk forces
/// a 1 MiB transient zlib output buffer and a permanent decompressed `String`.
/// Capping at 256 entries keeps real-world metadata available without letting
/// attacker text dominate decode peak memory.
pub(crate) const MAX_TEXT_CHUNKS: usize = 256;

/// Maximum total compressed bytes we will pass through zlib decompression for
/// zTXt/iTXt text payloads across the whole file. Bounds aggregate decompress
/// CPU time and transient buffer usage independent of `MAX_TEXT_CHUNKS`.
pub(crate) const MAX_TEXT_COMPRESSED_BYTES: u64 = 4 * 1024 * 1024;

/// Collected ancillary chunk data.
#[derive(Clone, Debug, Default)]
pub(crate) struct PngAncillary {
    /// PLTE palette entries (R, G, B triples).
    pub palette: Option<Vec<u8>>,
    /// tRNS transparency data (raw bytes, interpretation depends on color type).
    pub trns: Option<Vec<u8>>,
    /// Decompressed ICC profile from iCCP chunk.
    pub icc_profile: Option<Vec<u8>>,
    /// At least one iCCP chunk did not yield a profile.
    pub invalid_icc_profile: bool,
    /// gAMA value (scaled by 100000).
    pub gamma: Option<u32>,
    /// sRGB rendering intent (0-3).
    pub srgb_intent: Option<u8>,
    /// cHRM chromaticities (8 i32 values: wx, wy, rx, ry, gx, gy, bx, by).
    /// Signed to support wide-gamut spaces with imaginary primaries.
    pub chrm: Option<[i32; 8]>,
    /// cICP: colour primaries, transfer function, matrix coeffs, full range flag.
    pub cicp: Option<[u8; 4]>,
    /// cLLi: max content light level, max frame average light level (u32 each).
    pub clli: Option<[u32; 2]>,
    /// mDCV: mastering display color volume (raw 24 bytes).
    pub mdcv: Option<Vec<u8>>,
    /// eXIf: raw EXIF data.
    pub exif: Option<Vec<u8>>,
    /// XMP from iTXt chunk with keyword "XML:com.adobe.xmp".
    pub xmp: Option<Vec<u8>>,
    /// acTL animation control (num_frames, num_plays).
    pub actl: Option<(u32, u32)>,
    /// pHYs: pixels per unit X, pixels per unit Y, unit specifier.
    pub phys: Option<(u32, u32, u8)>,
    /// tEXt and zTXt text chunks (non-XMP).
    pub text_chunks: Vec<TextChunk>,
    /// bKGD background color.
    pub background: Option<PngBackground>,
    /// tIME last modification time.
    pub last_modified: Option<PngTime>,
    /// sBIT significant bits per channel.
    pub significant_bits: Option<SignificantBits>,
    /// Total bytes of IDAT/fdAT chunk payloads observed during decoding.
    ///
    /// Populated by the decoder's existing IDAT walk passes; never by
    /// [`collect`](Self::collect) itself (which stops at the first IDAT).
    pub idat_bytes: u64,
    /// First "creating tool" found in tEXt/zTXt/iTXt chunks with a
    /// `Software`, `Creator`, or `Comment` keyword. Matches the extraction
    /// rules used by [`crate::detect::probe`]; populated incrementally as
    /// text chunks are parsed so [`crate::detect::PngProbe::from_info`]
    /// produces the same value without a second scan.
    pub creating_tool: Option<String>,

    /// Running total of compressed bytes fed into zlib decompression for
    /// zTXt/iTXt chunks. Capped by [`MAX_TEXT_COMPRESSED_BYTES`]; once exceeded
    /// further compressed text payloads are dropped without decompression.
    pub text_compressed_bytes_consumed: u64,

    /// Ancillary chunks this collector did not interpret, in file order with
    /// each chunk's position relative to `IDAT`. APNG frame-stream structure
    /// (`fcTL`, `fdAT`) and the `iDOT` decode hint are never collected —
    /// they cannot be replayed verbatim onto different image data.
    ///
    /// Filled only when `keep_unknown` is on: verbatim payload copies are an
    /// opt-in (`PngDecodeConfig::collect_unknown_chunks`), not a decode tax.
    pub unknown_chunks: Vec<crate::chunk::OwnedAncillaryChunk>,
    /// Whether [`collect_unknown`](Self::collect_unknown) stores payloads.
    /// Set from `PngDecodeConfig::collect_unknown_chunks` by the decoder.
    pub keep_unknown: bool,
    /// Skip `iCCP` parsing/decompression when decode policy forbids ICC.
    pub skip_icc: bool,
    /// Skip `eXIf` extraction when decode policy forbids EXIF.
    pub skip_exif: bool,
    /// Skip XMP `iTXt` parsing/decompression when decode policy forbids XMP.
    pub skip_xmp: bool,
    /// Optional memory cap for ancillary allocations during probing.
    pub max_memory_bytes: Option<u64>,
    /// Cumulative ancillary bytes charged against `max_memory_bytes`.
    pub memory_used: u64,
    /// Optional animation frame cap (`acTL` / `fcTL`) enforced during full probes.
    pub max_frames: Option<u32>,
    /// Number of `fcTL` chunks seen so far when `max_frames` is enforced.
    pub fctl_count: u32,
}

impl PngAncillary {
    fn remaining_memory_budget(&self) -> Option<u64> {
        self.max_memory_bytes
            .map(|max| max.saturating_sub(self.memory_used))
    }

    fn charge_memory(&mut self, bytes: u64) -> crate::error::Result<()> {
        if let Some(max) = self.max_memory_bytes {
            let next = self.memory_used.saturating_add(bytes);
            if next > max {
                return Err(at!(PngError::LimitExceeded(
                    zencodec::LimitExceeded::Memory { actual: next, max }
                )));
            }
            self.memory_used = next;
        }
        Ok(())
    }

    fn check_frame_cap(&self, frames: u32) -> crate::error::Result<()> {
        if let Some(max) = self.max_frames
            && frames > max
        {
            return Err(at!(PngError::LimitExceeded(
                zencodec::LimitExceeded::Frames {
                    actual: frames,
                    max
                }
            )));
        }
        Ok(())
    }
    /// Collect metadata from a single chunk. Returns true if this is an IDAT chunk
    /// (signals the caller to stop collecting pre-IDAT metadata).
    pub fn collect(&mut self, chunk: &ChunkRef<'_>) -> crate::error::Result<bool> {
        match &chunk.chunk_type {
            b"IDAT" => return Ok(true),
            b"PLTE" => {
                if !chunk.data.len().is_multiple_of(3) || chunk.data.is_empty() {
                    return Err(at!(PngError::Decode("invalid PLTE chunk length".into())));
                }
                self.palette = Some(chunk.data.to_vec());
            }
            b"tRNS" if !chunk.data.is_empty() => {
                // For indexed color, tRNS must not exceed palette entries.
                // If oversized, discard data but preserve the chunk's presence
                // so we still output RGBA format (with all alpha=255).
                if let Some(ref palette) = self.palette {
                    let max_entries = palette.len() / 3;
                    if chunk.data.len() > max_entries {
                        self.trns = Some(Vec::new());
                    } else {
                        self.trns = Some(chunk.data.to_vec());
                    }
                } else {
                    self.trns = Some(chunk.data.to_vec());
                }
            }
            b"iCCP" => {
                if !self.skip_icc {
                    match self.parse_iccp(chunk.data) {
                        Ok(()) => {}
                        Err(e) if matches!(e.error(), PngError::LimitExceeded(_)) => {
                            return Err(e);
                        }
                        Err(_) => {
                            self.invalid_icc_profile = true;
                        }
                    }
                }
            }
            b"gAMA" if chunk.data.len() == 4 => {
                self.gamma = Some(u32::from_be_bytes(chunk.data[..4].try_into().unwrap()));
            }
            b"sRGB" if !chunk.data.is_empty() => {
                self.srgb_intent = Some(chunk.data[0]);
            }
            b"cHRM" if chunk.data.len() == 32 => {
                let mut vals = [0i32; 8];
                for (i, v) in vals.iter_mut().enumerate() {
                    *v = i32::from_be_bytes(chunk.data[i * 4..(i + 1) * 4].try_into().unwrap());
                }
                self.chrm = Some(vals);
            }
            b"cICP" if chunk.data.len() == 4 => {
                self.cicp = Some(chunk.data[..4].try_into().unwrap());
            }
            b"cLLI" if chunk.data.len() == 8 => {
                let max_cll = u32::from_be_bytes(chunk.data[0..4].try_into().unwrap());
                let max_fall = u32::from_be_bytes(chunk.data[4..8].try_into().unwrap());
                self.clli = Some([max_cll, max_fall]);
            }
            b"mDCV" if chunk.data.len() == 24 => {
                self.mdcv = Some(chunk.data.to_vec());
            }
            b"eXIf" => {
                if !self.skip_exif {
                    self.charge_memory(chunk.data.len() as u64)?;
                    self.exif = Some(chunk.data.to_vec());
                }
            }
            b"iTXt" => {
                if !self.skip_xmp {
                    self.try_parse_xmp(chunk.data)?;
                }
                self.try_extract_creating_tool_itxt(chunk.data);
            }
            b"acTL" if chunk.data.len() == 8 => {
                let num_frames = u32::from_be_bytes(chunk.data[0..4].try_into().unwrap());
                let num_plays = u32::from_be_bytes(chunk.data[4..8].try_into().unwrap());
                if num_frames == 0 {
                    return Err(at!(PngError::Decode("acTL: num_frames must be > 0".into())));
                }
                if num_frames > 65536 {
                    return Err(at!(PngError::LimitExceeded(
                        zencodec::LimitExceeded::Frames {
                            actual: num_frames,
                            max: 65536,
                        }
                    )));
                }
                self.check_frame_cap(num_frames)?;
                self.actl = Some((num_frames, num_plays));
            }
            b"fcTL" => {
                self.fctl_count = self.fctl_count.saturating_add(1);
                self.check_frame_cap(self.fctl_count)?;
            }
            b"pHYs" if chunk.data.len() == 9 => {
                let ppux = u32::from_be_bytes(chunk.data[0..4].try_into().unwrap());
                let ppuy = u32::from_be_bytes(chunk.data[4..8].try_into().unwrap());
                let unit = chunk.data[8];
                self.phys = Some((ppux, ppuy, unit));
            }
            b"tEXt" => {
                self.parse_text(chunk.data, false)?;
            }
            b"zTXt" => {
                self.parse_ztxt(chunk.data)?;
            }
            b"bKGD" => {
                self.parse_bkgd(chunk.data);
            }
            b"tIME" if chunk.data.len() == 7 => {
                let year = u16::from_be_bytes(chunk.data[0..2].try_into().unwrap());
                self.last_modified = Some(PngTime {
                    year,
                    month: chunk.data[2],
                    day: chunk.data[3],
                    hour: chunk.data[4],
                    minute: chunk.data[5],
                    second: chunk.data[6],
                });
            }
            b"sBIT" => {
                self.parse_sbit(chunk.data);
            }
            _ => self.collect_unknown(chunk, crate::chunk::AncillaryPosition::BeforeIdat),
        }
        Ok(false)
    }

    /// Keep an uninterpreted ancillary chunk verbatim: ancillary-named
    /// (lowercase first letter), not part of APNG frame-stream structure and
    /// not the `iDOT` decode hint. Everything else reaching the `_` match
    /// arms — critical chunks, `PLTE` duplicates, `acTL` — stays dropped,
    /// matching what the decoder actually interprets.
    fn collect_unknown(&mut self, chunk: &ChunkRef<'_>, position: crate::chunk::AncillaryPosition) {
        const STRUCTURAL: [[u8; 4]; 3] = [*b"fcTL", *b"fdAT", *b"iDOT"];
        if !self.keep_unknown
            || chunk.chunk_type[0] & 0x20 == 0
            || STRUCTURAL.contains(&chunk.chunk_type)
        {
            return;
        }
        self.unknown_chunks.push(crate::chunk::OwnedAncillaryChunk {
            tag: chunk.chunk_type,
            data: chunk.data.to_vec(),
            position,
        });
    }

    /// Parse iCCP chunk: null-terminated profile name, compression method, compressed data.
    fn parse_iccp(&mut self, data: &[u8]) -> crate::error::Result<()> {
        // Find null terminator for profile name
        let null_pos = memchr::memchr(0, data).ok_or_else(|| {
            at!(PngError::Decode(
                "iCCP: missing profile name terminator".into()
            ))
        })?;

        // Byte after null is compression method (must be 0 = zlib)
        if null_pos + 2 > data.len() {
            return Err(at!(PngError::Decode(
                "iCCP: truncated after profile name".into(),
            )));
        }
        let compression_method = data[null_pos + 1];
        if compression_method != 0 {
            return Err(at!(PngError::Decode(alloc::format!(
                "iCCP: unknown compression method {}",
                compression_method
            ))));
        }

        let compressed = &data[null_pos + 2..];
        if compressed.is_empty() {
            return Ok(()); // No profile data
        }

        // Decompress using zenflate batch decompressor
        // ICC profiles are typically 1-4 KB, allocate generous output buffer
        const ICC_HARD_MAX: usize = 1024 * 1024; // 1 MB limit for ICC profiles
        let (max_output, bounded_by_limit) = match self.remaining_memory_budget() {
            Some(rem) => {
                let capped = rem.min(ICC_HARD_MAX as u64) as usize;
                if capped == 0 {
                    return Err(at!(PngError::LimitExceeded(
                        zencodec::LimitExceeded::Memory {
                            actual: self.memory_used.saturating_add(1),
                            max: self.max_memory_bytes.unwrap_or(0),
                        }
                    )));
                }
                (capped, rem < ICC_HARD_MAX as u64)
            }
            None => (ICC_HARD_MAX, false),
        };
        let mut output = vec![0u8; max_output];
        let mut decompressor = zenflate::Decompressor::new();
        let outcome = match decompressor.zlib_decompress(compressed, &mut output, Unstoppable) {
            Ok(outcome) => outcome,
            Err(zenflate::DecompressionError::InsufficientSpace) if bounded_by_limit => {
                return Err(at!(PngError::LimitExceeded(
                    zencodec::LimitExceeded::Memory {
                        actual: self
                            .memory_used
                            .saturating_add(max_output as u64)
                            .saturating_add(1),
                        max: self.max_memory_bytes.unwrap_or(0),
                    }
                )));
            }
            Err(e) => {
                return Err(at!(PngError::Decode(alloc::format!(
                    "iCCP decompression failed: {e:?}"
                ))));
            }
        };
        output.truncate(outcome.output_written);
        self.charge_memory(output.len() as u64)?;
        self.icc_profile = Some(output);
        Ok(())
    }

    /// Try to extract XMP from an iTXt chunk.
    fn try_parse_xmp(&mut self, data: &[u8]) -> crate::error::Result<()> {
        // iTXt: keyword(null) compression_flag(1) compression_method(1)
        //       language_tag(null) translated_keyword(null) text
        let keyword = b"XML:com.adobe.xmp";
        if data.len() <= keyword.len() + 1 {
            return Ok(());
        }
        if &data[..keyword.len()] != keyword.as_slice() || data[keyword.len()] != 0 {
            return Ok(());
        }

        let rest = &data[keyword.len() + 1..];
        if rest.len() < 2 {
            return Ok(());
        }

        let compression_flag = rest[0];
        let _compression_method = rest[1];
        let rest = &rest[2..];

        // Skip language tag (null-terminated)
        let lang_end = memchr::memchr(0, rest).unwrap_or(rest.len());
        if lang_end >= rest.len() {
            return Ok(());
        }
        let rest = &rest[lang_end + 1..];

        // Skip translated keyword (null-terminated)
        let trans_end = memchr::memchr(0, rest).unwrap_or(rest.len());
        if trans_end >= rest.len() {
            return Ok(());
        }
        let text_data = &rest[trans_end + 1..];

        if compression_flag == 0 {
            // Uncompressed
            if !text_data.is_empty() {
                self.charge_memory(text_data.len() as u64)?;
                self.xmp = Some(text_data.to_vec());
            }
        } else if compression_flag == 1 {
            // zlib compressed — share the per-file compressed-text budget with
            // zTXt to bound aggregate decompression CPU/transient memory.
            let new_consumed = self
                .text_compressed_bytes_consumed
                .saturating_add(text_data.len() as u64);
            if new_consumed > MAX_TEXT_COMPRESSED_BYTES {
                return Ok(());
            }
            self.text_compressed_bytes_consumed = new_consumed;
            const XMP_HARD_MAX: usize = 4 * 1024 * 1024; // 4 MB limit for XMP
            let (max_output, bounded_by_limit) = match self.remaining_memory_budget() {
                Some(rem) => {
                    let capped = rem.min(XMP_HARD_MAX as u64) as usize;
                    if capped == 0 {
                        return Err(at!(PngError::LimitExceeded(
                            zencodec::LimitExceeded::Memory {
                                actual: self.memory_used.saturating_add(1),
                                max: self.max_memory_bytes.unwrap_or(0),
                            }
                        )));
                    }
                    (capped, rem < XMP_HARD_MAX as u64)
                }
                None => (XMP_HARD_MAX, false),
            };
            let mut output = vec![0u8; max_output];
            let mut decompressor = zenflate::Decompressor::new();
            match decompressor.zlib_decompress(text_data, &mut output, Unstoppable) {
                Ok(outcome) => {
                    output.truncate(outcome.output_written);
                    if !output.is_empty() {
                        self.charge_memory(output.len() as u64)?;
                        self.xmp = Some(output);
                    }
                }
                Err(zenflate::DecompressionError::InsufficientSpace) if bounded_by_limit => {
                    return Err(at!(PngError::LimitExceeded(
                        zencodec::LimitExceeded::Memory {
                            actual: self
                                .memory_used
                                .saturating_add(max_output as u64)
                                .saturating_add(1),
                            max: self.max_memory_bytes.unwrap_or(0),
                        }
                    )));
                }
                Err(_) => {}
            }
        }
        Ok(())
    }

    /// Try to extract a creating-tool string from an iTXt chunk.
    ///
    /// Mirrors the extraction logic in [`crate::detect::probe`] so that
    /// [`crate::detect::PngProbe::from_info`] produces the same value
    /// without a second chunk-level scan. iTXt is: keyword(null) compression_flag
    /// (1) compression_method(1) language_tag(null) translated_keyword(null) text.
    /// First match across all text chunks wins.
    fn try_extract_creating_tool_itxt(&mut self, data: &[u8]) {
        if self.creating_tool.is_some() || data.is_empty() {
            return;
        }
        let Some(null_pos) = data.iter().position(|&b| b == 0) else {
            return;
        };
        let keyword = match core::str::from_utf8(&data[..null_pos]) {
            Ok(s) => s,
            Err(_) => return,
        };
        if keyword != "Software" && keyword != "Creator" {
            return;
        }
        let rest = &data[null_pos + 1..];
        if rest.len() < 2 {
            return;
        }
        let after_method = &rest[2..];
        let Some(p1) = after_method.iter().position(|&b| b == 0) else {
            return;
        };
        let after_lang = &after_method[p1 + 1..];
        let Some(p2) = after_lang.iter().position(|&b| b == 0) else {
            return;
        };
        let text = &after_lang[p2 + 1..];
        // detect::probe does not decompress iTXt; replicate that exactly.
        if let Ok(s) = core::str::from_utf8(text) {
            self.creating_tool = Some(String::from(s));
        }
    }

    /// Parse tEXt chunk: keyword\0text (Latin-1).
    fn parse_text(&mut self, data: &[u8], compressed: bool) -> crate::error::Result<()> {
        if let Some(null_pos) = memchr::memchr(0, data) {
            let keyword = &data[..null_pos];
            let text = &data[null_pos + 1..];
            if !keyword.is_empty() && keyword.len() <= 79 {
                self.charge_memory((keyword.len() + text.len()) as u64)?;
                // Latin-1 → UTF-8 (lossy for non-ASCII but preserves valid text)
                let kw: String = keyword.iter().map(|&b| b as char).collect();
                let val: String = text.iter().map(|&b| b as char).collect();
                // Match detect::probe: only uncompressed tEXt with Software,
                // Creator, or Comment keywords contributes to creating_tool.
                // zTXt (compressed) is not considered. First match wins.
                if !compressed
                    && self.creating_tool.is_none()
                    && (kw == "Software" || kw == "Creator" || kw == "Comment")
                {
                    self.creating_tool = Some(val.clone());
                }
                if self.text_chunks.len() >= MAX_TEXT_CHUNKS {
                    // Silently drop further text chunks; creating_tool above
                    // still gets the first match for detect::probe parity.
                    return Ok(());
                }
                self.text_chunks.push(TextChunk {
                    keyword: kw,
                    text: val,
                    compressed,
                });
            }
        }
        Ok(())
    }

    /// Parse zTXt chunk: keyword\0compression_method + compressed_text.
    fn parse_ztxt(&mut self, data: &[u8]) -> crate::error::Result<()> {
        let Some(null_pos) = memchr::memchr(0, data) else {
            return Ok(());
        };
        let keyword = &data[..null_pos];
        if keyword.is_empty() || keyword.len() > 79 {
            return Ok(());
        }
        // Byte after null is compression method (must be 0 = zlib)
        if null_pos + 1 >= data.len() {
            return Ok(());
        }
        let compression_method = data[null_pos + 1];
        if compression_method != 0 {
            return Ok(());
        }
        let compressed = &data[null_pos + 2..];
        if compressed.is_empty() {
            return Ok(());
        }

        // Skip decompression entirely once we've hit either cap. Bounds the
        // attacker's ability to drive transient 1-MiB zlib output buffers and
        // permanent decompressed-text storage via many small zTXt chunks.
        if self.text_chunks.len() >= MAX_TEXT_CHUNKS {
            return Ok(());
        }
        let new_consumed = self
            .text_compressed_bytes_consumed
            .saturating_add(compressed.len() as u64);
        if new_consumed > MAX_TEXT_COMPRESSED_BYTES {
            return Ok(());
        }
        self.text_compressed_bytes_consumed = new_consumed;

        // Decompress
        const ZTXT_HARD_MAX: usize = 1024 * 1024; // 1 MB limit for text
        let (max_output, bounded_by_limit) = match self.remaining_memory_budget() {
            Some(rem) => {
                let capped = rem.min(ZTXT_HARD_MAX as u64) as usize;
                if capped == 0 {
                    return Err(at!(PngError::LimitExceeded(
                        zencodec::LimitExceeded::Memory {
                            actual: self.memory_used.saturating_add(1),
                            max: self.max_memory_bytes.unwrap_or(0),
                        }
                    )));
                }
                (capped, rem < ZTXT_HARD_MAX as u64)
            }
            None => (ZTXT_HARD_MAX, false),
        };
        let mut output = vec![0u8; max_output];
        let mut decompressor = zenflate::Decompressor::new();
        match decompressor.zlib_decompress(compressed, &mut output, Unstoppable) {
            Ok(outcome) => {
                output.truncate(outcome.output_written);
                self.charge_memory((keyword.len() + output.len()) as u64)?;
                let kw: String = keyword.iter().map(|&b| b as char).collect();
                let val: String = output.iter().map(|&b| b as char).collect();
                self.text_chunks.push(TextChunk {
                    keyword: kw,
                    text: val,
                    compressed: true,
                });
            }
            Err(zenflate::DecompressionError::InsufficientSpace) if bounded_by_limit => {
                return Err(at!(PngError::LimitExceeded(
                    zencodec::LimitExceeded::Memory {
                        actual: self
                            .memory_used
                            .saturating_add(max_output as u64)
                            .saturating_add(1),
                        max: self.max_memory_bytes.unwrap_or(0),
                    }
                )));
            }
            Err(_) => {}
        }
        Ok(())
    }

    /// Parse bKGD chunk. Interpretation depends on color type (from PLTE presence).
    fn parse_bkgd(&mut self, data: &[u8]) {
        if self.palette.is_some() {
            // Indexed: 1 byte palette index
            if data.len() == 1 {
                self.background = Some(PngBackground::Indexed(data[0]));
            }
        } else if data.len() == 2 {
            // Grayscale: 2 bytes (u16)
            let val = u16::from_be_bytes(data[0..2].try_into().unwrap());
            self.background = Some(PngBackground::Gray(val));
        } else if data.len() == 6 {
            // RGB: 6 bytes (3 × u16)
            let r = u16::from_be_bytes(data[0..2].try_into().unwrap());
            let g = u16::from_be_bytes(data[2..4].try_into().unwrap());
            let b = u16::from_be_bytes(data[4..6].try_into().unwrap());
            self.background = Some(PngBackground::Rgb(r, g, b));
        }
    }

    /// Parse sBIT chunk. Length depends on color type.
    fn parse_sbit(&mut self, data: &[u8]) {
        // sBIT length determines color type:
        // 1 byte = grayscale, 2 bytes = grayscale+alpha, 3 bytes = RGB or indexed, 4 bytes = RGBA
        // We determine which based on whether palette is present and data length.
        match data.len() {
            1 => {
                self.significant_bits = Some(SignificantBits::Gray(data[0]));
            }
            2 => {
                self.significant_bits = Some(SignificantBits::GrayAlpha(data[0], data[1]));
            }
            3 => {
                // RGB (or indexed, which also uses 3 bytes for sBIT)
                self.significant_bits = Some(SignificantBits::Rgb(data[0], data[1], data[2]));
            }
            4 => {
                self.significant_bits =
                    Some(SignificantBits::Rgba(data[0], data[1], data[2], data[3]));
            }
            _ => {} // ignore invalid lengths
        }
    }

    /// Collect late metadata from post-IDAT chunks (eXIf, iTXt that some
    /// encoders place after IDAT).
    pub fn collect_late(&mut self, chunk: &ChunkRef<'_>) {
        let _ = self.collect_late_checked(chunk);
    }

    /// Checked variant of [`collect_late`](Self::collect_late) used by probes
    /// enforcing memory or animation frame limits.
    pub fn collect_late_checked(&mut self, chunk: &ChunkRef<'_>) -> crate::error::Result<()> {
        match &chunk.chunk_type {
            b"eXIf" if self.exif.is_none() => {
                if !self.skip_exif {
                    self.charge_memory(chunk.data.len() as u64)?;
                    self.exif = Some(chunk.data.to_vec());
                }
            }
            b"iTXt" => {
                if !self.skip_xmp && self.xmp.is_none() {
                    self.try_parse_xmp(chunk.data)?;
                }
                self.try_extract_creating_tool_itxt(chunk.data);
            }
            b"tEXt" => {
                self.parse_text(chunk.data, false)?;
            }
            b"zTXt" => {
                self.parse_ztxt(chunk.data)?;
            }
            b"fcTL" => {
                self.fctl_count = self.fctl_count.saturating_add(1);
                self.check_frame_cap(self.fctl_count)?;
            }
            b"tIME" if self.last_modified.is_none() && chunk.data.len() == 7 => {
                let year = u16::from_be_bytes(chunk.data[0..2].try_into().unwrap());
                self.last_modified = Some(PngTime {
                    year,
                    month: chunk.data[2],
                    day: chunk.data[3],
                    hour: chunk.data[4],
                    minute: chunk.data[5],
                    second: chunk.data[6],
                });
            }
            _ => self.collect_unknown(chunk, crate::chunk::AncillaryPosition::AfterIdat),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_chunk<'a>(chunk_type: &[u8; 4], data: &'a [u8]) -> ChunkRef<'a> {
        ChunkRef {
            chunk_type: *chunk_type,
            data,
        }
    }

    // ---- PngAncillary::collect ----

    #[test]
    fn collect_idat_returns_true() {
        let mut anc = PngAncillary::default();
        let chunk = make_chunk(b"IDAT", &[]);
        assert!(anc.collect(&chunk).unwrap());
    }

    #[test]
    fn collect_plte() {
        let mut anc = PngAncillary::default();
        let data = [255, 0, 0, 0, 255, 0, 0, 0, 255]; // 3 entries
        let chunk = make_chunk(b"PLTE", &data);
        assert!(!anc.collect(&chunk).unwrap());
        assert_eq!(anc.palette.as_ref().unwrap().len(), 9);
    }

    #[test]
    fn collect_plte_invalid_length() {
        let mut anc = PngAncillary::default();
        let data = [255, 0]; // not a multiple of 3
        let chunk = make_chunk(b"PLTE", &data);
        assert!(anc.collect(&chunk).is_err());
    }

    #[test]
    fn collect_plte_empty() {
        let mut anc = PngAncillary::default();
        let chunk = make_chunk(b"PLTE", &[]);
        assert!(anc.collect(&chunk).is_err());
    }

    #[test]
    fn collect_trns_basic() {
        let mut anc = PngAncillary::default();
        let data = [128, 64];
        let chunk = make_chunk(b"tRNS", &data);
        assert!(!anc.collect(&chunk).unwrap());
        assert_eq!(anc.trns.as_ref().unwrap(), &data);
    }

    #[test]
    fn collect_trns_empty_ignored() {
        let mut anc = PngAncillary::default();
        let chunk = make_chunk(b"tRNS", &[]);
        assert!(!anc.collect(&chunk).unwrap());
        assert!(anc.trns.is_none());
    }

    #[test]
    fn collect_trns_oversized_after_plte() {
        let mut anc = PngAncillary::default();
        // 2-entry palette
        anc.collect(&make_chunk(b"PLTE", &[0, 0, 0, 255, 255, 255]))
            .unwrap();
        // tRNS with 3 entries (more than palette)
        anc.collect(&make_chunk(b"tRNS", &[128, 64, 32])).unwrap();
        // Should store empty vec (presence preserved, data discarded)
        assert_eq!(anc.trns.as_ref().unwrap().len(), 0);
    }

    #[test]
    fn collect_gama() {
        let mut anc = PngAncillary::default();
        let data = 45455u32.to_be_bytes(); // sRGB gamma
        anc.collect(&make_chunk(b"gAMA", &data)).unwrap();
        assert_eq!(anc.gamma, Some(45455));
    }

    #[test]
    fn collect_gama_wrong_size() {
        let mut anc = PngAncillary::default();
        anc.collect(&make_chunk(b"gAMA", &[0, 0])).unwrap();
        assert!(anc.gamma.is_none());
    }

    #[test]
    fn collect_srgb() {
        let mut anc = PngAncillary::default();
        anc.collect(&make_chunk(b"sRGB", &[1])).unwrap();
        assert_eq!(anc.srgb_intent, Some(1));
    }

    #[test]
    fn collect_srgb_empty() {
        let mut anc = PngAncillary::default();
        anc.collect(&make_chunk(b"sRGB", &[])).unwrap();
        assert!(anc.srgb_intent.is_none());
    }

    #[test]
    fn collect_chrm() {
        let mut anc = PngAncillary::default();
        let mut data = [0u8; 32];
        for i in 0..8 {
            let val = (i as i32 + 1) * 10000;
            data[i * 4..i * 4 + 4].copy_from_slice(&val.to_be_bytes());
        }
        anc.collect(&make_chunk(b"cHRM", &data)).unwrap();
        let chrm = anc.chrm.unwrap();
        assert_eq!(chrm[0], 10000);
        assert_eq!(chrm[7], 80000);
    }

    #[test]
    fn collect_chrm_wrong_size() {
        let mut anc = PngAncillary::default();
        anc.collect(&make_chunk(b"cHRM", &[0; 16])).unwrap();
        assert!(anc.chrm.is_none());
    }

    #[test]
    fn collect_cicp() {
        let mut anc = PngAncillary::default();
        anc.collect(&make_chunk(b"cICP", &[1, 13, 0, 1])).unwrap();
        assert_eq!(anc.cicp, Some([1, 13, 0, 1]));
    }

    #[test]
    fn collect_clli() {
        let mut anc = PngAncillary::default();
        let mut data = [0u8; 8];
        data[0..4].copy_from_slice(&1000u32.to_be_bytes());
        data[4..8].copy_from_slice(&500u32.to_be_bytes());
        anc.collect(&make_chunk(b"cLLI", &data)).unwrap();
        assert_eq!(anc.clli, Some([1000, 500]));
    }

    #[test]
    fn collect_mdcv() {
        let mut anc = PngAncillary::default();
        let data = [0u8; 24];
        anc.collect(&make_chunk(b"mDCV", &data)).unwrap();
        assert!(anc.mdcv.is_some());
    }

    #[test]
    fn collect_exif() {
        let mut anc = PngAncillary::default();
        let data = b"Exif\x00\x00MM";
        anc.collect(&make_chunk(b"eXIf", data)).unwrap();
        assert_eq!(anc.exif.as_ref().unwrap(), data);
    }

    #[test]
    fn collect_actl() {
        let mut anc = PngAncillary::default();
        let mut data = [0u8; 8];
        data[0..4].copy_from_slice(&10u32.to_be_bytes());
        data[4..8].copy_from_slice(&0u32.to_be_bytes());
        anc.collect(&make_chunk(b"acTL", &data)).unwrap();
        assert_eq!(anc.actl, Some((10, 0)));
    }

    #[test]
    fn collect_unknown_off_by_default() {
        // Without keep_unknown the verbatim copies never happen — ordinary
        // decode/probe pays nothing for the feature.
        let mut anc = PngAncillary::default();
        anc.collect(&make_chunk(b"vpAg", &[1, 2, 3])).unwrap();
        anc.collect_late(&make_chunk(b"vpAg", &[4, 5, 6]));
        assert!(anc.unknown_chunks.is_empty());
    }

    #[test]
    fn collect_unknown_chunk_recorded() {
        let mut anc = PngAncillary {
            keep_unknown: true,
            ..Default::default()
        };
        anc.collect(&make_chunk(b"vpAg", &[1, 2, 3])).unwrap();
        // No semantic fields changed; the chunk is kept verbatim instead.
        assert!(anc.palette.is_none());
        assert_eq!(anc.unknown_chunks.len(), 1);
        assert_eq!(&anc.unknown_chunks[0].tag, b"vpAg");
        assert_eq!(anc.unknown_chunks[0].data, &[1, 2, 3]);
        assert_eq!(
            anc.unknown_chunks[0].position,
            crate::chunk::AncillaryPosition::BeforeIdat
        );
        assert!(anc.unknown_chunks[0].is_safe_to_copy());
        // Interpreted chunks never land in the unknown list.
        anc.collect(&make_chunk(b"tEXt", b"k\0v")).unwrap();
        assert_eq!(anc.unknown_chunks.len(), 1);
        // An uninterpreted unsafe-to-copy chunk is still reported; dropping
        // it across a re-encode is the caller's copy policy, not ours.
        anc.collect(&make_chunk(b"vpAG", &[7])).unwrap();
        assert!(!anc.unknown_chunks[1].is_safe_to_copy());
    }

    #[test]
    fn collect_unknown_skips_structural_and_critical() {
        let mut anc = PngAncillary {
            keep_unknown: true,
            ..Default::default()
        };
        for tag in [b"fcTL", b"fdAT", b"iDOT", b"IDAT", b"IHDR"] {
            anc.collect_late(&make_chunk(tag, &[1, 2, 3]));
        }
        assert!(anc.unknown_chunks.is_empty());
        // APLTE-style junk: a critical-named record is not ancillary data.
        anc.collect(&make_chunk(b"ABCD", &[1])).unwrap();
        assert!(anc.unknown_chunks.is_empty());
    }

    // ---- collect_late ----

    #[test]
    fn collect_late_exif() {
        let mut anc = PngAncillary::default();
        let data = b"late exif";
        anc.collect_late(&make_chunk(b"eXIf", data));
        assert_eq!(anc.exif.as_ref().unwrap(), data);
    }

    #[test]
    fn collect_late_exif_no_overwrite() {
        let mut anc = PngAncillary {
            exif: Some(b"first".to_vec()),
            ..Default::default()
        };
        anc.collect_late(&make_chunk(b"eXIf", b"second"));
        assert_eq!(anc.exif.as_ref().unwrap(), b"first");
    }

    #[test]
    fn collect_late_unknown_recorded_after_idat() {
        let mut anc = PngAncillary {
            keep_unknown: true,
            ..Default::default()
        };
        anc.collect_late(&make_chunk(b"zZzZ", &[1, 2, 3]));
        assert_eq!(anc.unknown_chunks.len(), 1);
        assert_eq!(
            anc.unknown_chunks[0].position,
            crate::chunk::AncillaryPosition::AfterIdat
        );
    }

    // ---- XMP parsing ----

    #[test]
    fn xmp_uncompressed() {
        let mut anc = PngAncillary::default();
        // Build iTXt chunk data for XMP
        let mut data = Vec::new();
        data.extend_from_slice(b"XML:com.adobe.xmp");
        data.push(0); // null terminator
        data.push(0); // compression_flag = 0 (uncompressed)
        data.push(0); // compression_method
        data.push(0); // language tag (empty, null-terminated)
        data.push(0); // translated keyword (empty, null-terminated)
        data.extend_from_slice(b"<x:xmpmeta/>");
        anc.collect(&make_chunk(b"iTXt", &data)).unwrap();
        assert_eq!(anc.xmp.as_ref().unwrap(), b"<x:xmpmeta/>");
    }

    #[test]
    fn xmp_wrong_keyword_ignored() {
        let mut anc = PngAncillary::default();
        let mut data = Vec::new();
        data.extend_from_slice(b"Description");
        data.push(0);
        data.push(0);
        data.push(0);
        data.push(0);
        data.push(0);
        data.extend_from_slice(b"some text");
        anc.collect(&make_chunk(b"iTXt", &data)).unwrap();
        assert!(anc.xmp.is_none());
    }

    #[test]
    fn xmp_too_short_ignored() {
        let mut anc = PngAncillary::default();
        anc.collect(&make_chunk(b"iTXt", b"XML:com.adobe.xmp"))
            .unwrap();
        assert!(anc.xmp.is_none());
    }

    // ---- iCCP parsing ----

    #[test]
    fn iccp_valid_profile() {
        let mut anc = PngAncillary::default();
        // Build iCCP: "sRGB\0" + compression_method(0) + zlib-compressed data
        let mut data = Vec::new();
        data.extend_from_slice(b"sRGB");
        data.push(0); // null terminator
        data.push(0); // compression method = zlib

        // Compress some dummy ICC data
        let icc_data = b"dummy icc profile data for testing";
        let mut compressor = zenflate::Compressor::new(zenflate::CompressionLevel::new(1));
        let bound = zenflate::Compressor::zlib_compress_bound(icc_data.len());
        let mut compressed = vec![0u8; bound];
        let len = compressor
            .zlib_compress(icc_data, &mut compressed, Unstoppable)
            .unwrap();
        data.extend_from_slice(&compressed[..len]);

        anc.collect(&make_chunk(b"iCCP", &data)).unwrap();
        assert_eq!(anc.icc_profile.as_ref().unwrap(), icc_data);
    }

    #[test]
    fn iccp_no_null_terminator() {
        let mut anc = PngAncillary::default();
        // iCCP without null terminator — should silently fail (ancillary)
        anc.collect(&make_chunk(b"iCCP", b"sRGB")).unwrap();
        assert!(anc.icc_profile.is_none());
    }

    #[test]
    fn iccp_bad_compression() {
        let mut anc = PngAncillary::default();
        let mut data = Vec::new();
        data.extend_from_slice(b"sRGB");
        data.push(0);
        data.push(1); // bad compression method
        data.push(0);
        anc.collect(&make_chunk(b"iCCP", &data)).unwrap();
        assert!(anc.icc_profile.is_none());
    }

    #[test]
    fn iccp_truncated_after_name() {
        let mut anc = PngAncillary::default();
        let data = [b's', b'R', b'G', b'B', 0]; // null terminator but no compression byte
        anc.collect(&make_chunk(b"iCCP", &data)).unwrap();
        assert!(anc.icc_profile.is_none());
    }

    // ---- FrameControl ----

    #[test]
    fn fctl_delay_den_zero_treated_as_100() {
        let mut data = [0u8; 26];
        // width=1, height=1
        data[4..8].copy_from_slice(&1u32.to_be_bytes());
        data[8..12].copy_from_slice(&1u32.to_be_bytes());
        // delay_num=5, delay_den=0
        data[20..22].copy_from_slice(&5u16.to_be_bytes());
        data[22..24].copy_from_slice(&0u16.to_be_bytes());

        let fctl = FrameControl::parse(&data, 100, 100).unwrap();
        assert_eq!(fctl.delay_ms(), 50); // 5/100 * 1000 = 50ms
    }

    // ---- pHYs parsing ----

    #[test]
    fn collect_phys_meter() {
        let mut anc = PngAncillary::default();
        let mut data = [0u8; 9];
        data[0..4].copy_from_slice(&3780u32.to_be_bytes()); // ~96 DPI
        data[4..8].copy_from_slice(&3780u32.to_be_bytes());
        data[8] = 1; // meter
        anc.collect(&make_chunk(b"pHYs", &data)).unwrap();
        assert_eq!(anc.phys, Some((3780, 3780, 1)));
    }

    #[test]
    fn collect_phys_unknown_unit() {
        let mut anc = PngAncillary::default();
        let mut data = [0u8; 9];
        data[0..4].copy_from_slice(&1u32.to_be_bytes());
        data[4..8].copy_from_slice(&2u32.to_be_bytes());
        data[8] = 0; // unknown
        anc.collect(&make_chunk(b"pHYs", &data)).unwrap();
        assert_eq!(anc.phys, Some((1, 2, 0)));
    }

    #[test]
    fn collect_phys_wrong_size_ignored() {
        let mut anc = PngAncillary::default();
        anc.collect(&make_chunk(b"pHYs", &[0; 5])).unwrap();
        assert!(anc.phys.is_none());
    }

    // ---- tEXt parsing ----

    #[test]
    fn collect_text_basic() {
        let mut anc = PngAncillary::default();
        let mut data = Vec::new();
        data.extend_from_slice(b"Comment");
        data.push(0);
        data.extend_from_slice(b"hello world");
        anc.collect(&make_chunk(b"tEXt", &data)).unwrap();
        assert_eq!(anc.text_chunks.len(), 1);
        assert_eq!(anc.text_chunks[0].keyword, "Comment");
        assert_eq!(anc.text_chunks[0].text, "hello world");
        assert!(!anc.text_chunks[0].compressed);
    }

    #[test]
    fn collect_text_empty_value() {
        let mut anc = PngAncillary::default();
        let mut data = Vec::new();
        data.extend_from_slice(b"Title");
        data.push(0);
        // empty value
        anc.collect(&make_chunk(b"tEXt", &data)).unwrap();
        assert_eq!(anc.text_chunks.len(), 1);
        assert_eq!(anc.text_chunks[0].keyword, "Title");
        assert_eq!(anc.text_chunks[0].text, "");
    }

    #[test]
    fn collect_text_no_null_ignored() {
        let mut anc = PngAncillary::default();
        // No null separator — should be ignored
        anc.collect(&make_chunk(b"tEXt", b"nodivider")).unwrap();
        assert!(anc.text_chunks.is_empty());
    }

    #[test]
    fn collect_text_keyword_too_long_ignored() {
        let mut anc = PngAncillary::default();
        let mut data = Vec::new();
        data.extend_from_slice(&[b'A'; 80]); // 80 bytes > 79 limit
        data.push(0);
        data.extend_from_slice(b"value");
        anc.collect(&make_chunk(b"tEXt", &data)).unwrap();
        assert!(anc.text_chunks.is_empty());
    }

    #[test]
    fn collect_text_multiple_chunks() {
        let mut anc = PngAncillary::default();
        let mut d1 = Vec::new();
        d1.extend_from_slice(b"Author");
        d1.push(0);
        d1.extend_from_slice(b"Alice");
        let mut d2 = Vec::new();
        d2.extend_from_slice(b"Comment");
        d2.push(0);
        d2.extend_from_slice(b"test image");
        anc.collect(&make_chunk(b"tEXt", &d1)).unwrap();
        anc.collect(&make_chunk(b"tEXt", &d2)).unwrap();
        assert_eq!(anc.text_chunks.len(), 2);
        assert_eq!(anc.text_chunks[0].keyword, "Author");
        assert_eq!(anc.text_chunks[1].keyword, "Comment");
    }

    // ---- zTXt parsing ----

    #[test]
    fn collect_ztxt_basic() {
        let mut anc = PngAncillary::default();
        let mut data = Vec::new();
        data.extend_from_slice(b"Comment");
        data.push(0);
        data.push(0); // compression method = zlib

        let text = b"compressed text data";
        let mut compressor = zenflate::Compressor::new(zenflate::CompressionLevel::new(1));
        let bound = zenflate::Compressor::zlib_compress_bound(text.len());
        let mut compressed = vec![0u8; bound];
        let len = compressor
            .zlib_compress(text, &mut compressed, Unstoppable)
            .unwrap();
        data.extend_from_slice(&compressed[..len]);

        anc.collect(&make_chunk(b"zTXt", &data)).unwrap();
        assert_eq!(anc.text_chunks.len(), 1);
        assert_eq!(anc.text_chunks[0].keyword, "Comment");
        assert_eq!(anc.text_chunks[0].text, "compressed text data");
        assert!(anc.text_chunks[0].compressed);
    }

    #[test]
    fn collect_ztxt_bad_compression_method_ignored() {
        let mut anc = PngAncillary::default();
        let mut data = Vec::new();
        data.extend_from_slice(b"Comment");
        data.push(0);
        data.push(1); // bad compression method
        data.extend_from_slice(&[0; 10]);
        anc.collect(&make_chunk(b"zTXt", &data)).unwrap();
        assert!(anc.text_chunks.is_empty());
    }

    // ---- bKGD parsing ----

    #[test]
    fn collect_bkgd_indexed() {
        let mut anc = PngAncillary::default();
        // Set palette so bKGD interprets as indexed
        anc.collect(&make_chunk(b"PLTE", &[0, 0, 0, 255, 255, 255]))
            .unwrap();
        anc.collect(&make_chunk(b"bKGD", &[1])).unwrap();
        assert_eq!(anc.background, Some(PngBackground::Indexed(1)));
    }

    #[test]
    fn collect_bkgd_gray() {
        let mut anc = PngAncillary::default();
        let data = 128u16.to_be_bytes();
        anc.collect(&make_chunk(b"bKGD", &data)).unwrap();
        assert_eq!(anc.background, Some(PngBackground::Gray(128)));
    }

    #[test]
    fn collect_bkgd_rgb() {
        let mut anc = PngAncillary::default();
        let mut data = [0u8; 6];
        data[0..2].copy_from_slice(&100u16.to_be_bytes());
        data[2..4].copy_from_slice(&200u16.to_be_bytes());
        data[4..6].copy_from_slice(&300u16.to_be_bytes());
        anc.collect(&make_chunk(b"bKGD", &data)).unwrap();
        assert_eq!(anc.background, Some(PngBackground::Rgb(100, 200, 300)));
    }

    #[test]
    fn collect_bkgd_wrong_size_ignored() {
        let mut anc = PngAncillary::default();
        anc.collect(&make_chunk(b"bKGD", &[0; 4])).unwrap();
        assert!(anc.background.is_none());
    }

    // ---- tIME parsing ----

    #[test]
    fn collect_time_valid() {
        let mut anc = PngAncillary::default();
        let mut data = [0u8; 7];
        data[0..2].copy_from_slice(&2026u16.to_be_bytes());
        data[2] = 3; // month
        data[3] = 18; // day
        data[4] = 14; // hour
        data[5] = 30; // minute
        data[6] = 0; // second
        anc.collect(&make_chunk(b"tIME", &data)).unwrap();
        let t = anc.last_modified.unwrap();
        assert_eq!(t.year, 2026);
        assert_eq!(t.month, 3);
        assert_eq!(t.day, 18);
        assert_eq!(t.hour, 14);
        assert_eq!(t.minute, 30);
        assert_eq!(t.second, 0);
    }

    #[test]
    fn collect_time_wrong_size_ignored() {
        let mut anc = PngAncillary::default();
        anc.collect(&make_chunk(b"tIME", &[0; 5])).unwrap();
        assert!(anc.last_modified.is_none());
    }

    #[test]
    fn collect_late_time() {
        let mut anc = PngAncillary::default();
        let mut data = [0u8; 7];
        data[0..2].copy_from_slice(&2025u16.to_be_bytes());
        data[2] = 12;
        data[3] = 25;
        data[4] = 0;
        data[5] = 0;
        data[6] = 0;
        anc.collect_late(&make_chunk(b"tIME", &data));
        let t = anc.last_modified.unwrap();
        assert_eq!(t.year, 2025);
        assert_eq!(t.month, 12);
        assert_eq!(t.day, 25);
    }

    // ---- sBIT parsing ----

    #[test]
    fn collect_sbit_gray() {
        let mut anc = PngAncillary::default();
        anc.collect(&make_chunk(b"sBIT", &[5])).unwrap();
        assert_eq!(anc.significant_bits, Some(SignificantBits::Gray(5)));
    }

    #[test]
    fn collect_sbit_gray_alpha() {
        let mut anc = PngAncillary::default();
        anc.collect(&make_chunk(b"sBIT", &[5, 8])).unwrap();
        assert_eq!(anc.significant_bits, Some(SignificantBits::GrayAlpha(5, 8)));
    }

    #[test]
    fn collect_sbit_rgb() {
        let mut anc = PngAncillary::default();
        anc.collect(&make_chunk(b"sBIT", &[5, 6, 5])).unwrap();
        assert_eq!(anc.significant_bits, Some(SignificantBits::Rgb(5, 6, 5)));
    }

    #[test]
    fn collect_sbit_rgba() {
        let mut anc = PngAncillary::default();
        anc.collect(&make_chunk(b"sBIT", &[5, 6, 5, 8])).unwrap();
        assert_eq!(
            anc.significant_bits,
            Some(SignificantBits::Rgba(5, 6, 5, 8))
        );
    }

    #[test]
    fn collect_sbit_wrong_size_ignored() {
        let mut anc = PngAncillary::default();
        anc.collect(&make_chunk(b"sBIT", &[5, 6, 5, 8, 1])).unwrap();
        assert!(anc.significant_bits.is_none());
    }

    // ---- collect_late text chunks ----

    #[test]
    fn collect_late_text() {
        let mut anc = PngAncillary::default();
        let mut data = Vec::new();
        data.extend_from_slice(b"Comment");
        data.push(0);
        data.extend_from_slice(b"post-IDAT text");
        anc.collect_late(&make_chunk(b"tEXt", &data));
        assert_eq!(anc.text_chunks.len(), 1);
        assert_eq!(anc.text_chunks[0].text, "post-IDAT text");
    }

    // ---- Security: text-chunk caps (H2 regression tests) ----

    /// Build a tEXt chunk payload: keyword\0text.
    fn text_chunk(keyword: &[u8], text: &[u8]) -> Vec<u8> {
        let mut data = Vec::with_capacity(keyword.len() + 1 + text.len());
        data.extend_from_slice(keyword);
        data.push(0);
        data.extend_from_slice(text);
        data
    }

    #[test]
    fn text_chunk_count_capped_at_max() {
        // Push MAX_TEXT_CHUNKS + 50 distinct tEXt chunks; only MAX_TEXT_CHUNKS
        // should be retained. Empty-keyword guard requires non-empty kw.
        let mut anc = PngAncillary::default();
        for i in 0..(MAX_TEXT_CHUNKS + 50) {
            let kw = format!("Key{i}");
            let data = text_chunk(kw.as_bytes(), b"v");
            anc.collect(&make_chunk(b"tEXt", &data)).unwrap();
        }
        assert_eq!(anc.text_chunks.len(), MAX_TEXT_CHUNKS);
    }

    #[test]
    fn creating_tool_extracted_before_text_cap() {
        // Even after MAX_TEXT_CHUNKS is exhausted, the first matching
        // Software/Creator/Comment keyword must still populate creating_tool
        // for detect::probe parity.
        let mut anc = PngAncillary::default();
        // Fill text_chunks up to the cap with non-matching keywords first.
        for i in 0..MAX_TEXT_CHUNKS {
            let kw = format!("Other{i}");
            let data = text_chunk(kw.as_bytes(), b"v");
            anc.collect(&make_chunk(b"tEXt", &data)).unwrap();
        }
        assert_eq!(anc.text_chunks.len(), MAX_TEXT_CHUNKS);
        assert!(anc.creating_tool.is_none());
        // Now a Software chunk arrives past the cap: chunk is dropped, but
        // creating_tool is still extracted.
        let data = text_chunk(b"Software", b"zenpng-test/1.0");
        anc.collect(&make_chunk(b"tEXt", &data)).unwrap();
        assert_eq!(anc.text_chunks.len(), MAX_TEXT_CHUNKS);
        assert_eq!(anc.creating_tool.as_deref(), Some("zenpng-test/1.0"));
    }

    #[test]
    fn ztxt_compressed_budget_caps_consumption() {
        // Build a zTXt chunk with ~64 KiB of compressed payload. The first 64
        // chunks consume 4 MiB; the 65th must be dropped without decompression
        // (so text_compressed_bytes_consumed stops growing).
        let mut anc = PngAncillary::default();
        // Construct a minimal valid zTXt: keyword\0compression_method(0)+payload.
        // Use raw zlib-compressed bytes of "x" so each payload is small but
        // decompression succeeds when budget allows.
        let mut z = zenflate::Compressor::new(zenflate::CompressionLevel::fast());
        let payload = vec![b'x'; 65_000];
        let mut buf = vec![0u8; 70_000];
        let n = z.zlib_compress(&payload, &mut buf, Unstoppable).unwrap();
        buf.truncate(n);

        let mut chunk_data = Vec::new();
        chunk_data.extend_from_slice(b"K");
        chunk_data.push(0);
        chunk_data.push(0); // compression_method = zlib
        chunk_data.extend_from_slice(&buf);

        // Feed chunks until the cap is exceeded, then one more.
        let per_chunk = buf.len() as u64;
        let need = MAX_TEXT_COMPRESSED_BYTES.div_ceil(per_chunk) as usize;
        for _ in 0..need {
            anc.collect(&make_chunk(b"zTXt", &chunk_data)).unwrap();
        }
        let consumed_before = anc.text_compressed_bytes_consumed;
        assert!(consumed_before <= MAX_TEXT_COMPRESSED_BYTES);
        // One more chunk should be skipped without consuming budget.
        anc.collect(&make_chunk(b"zTXt", &chunk_data)).unwrap();
        assert_eq!(anc.text_compressed_bytes_consumed, consumed_before);
    }
}
