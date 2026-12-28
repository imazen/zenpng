//! PNG metadata chunk writing.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use zencodec::{Cicp, Metadata};
use zenflate::{CompressionLevel, Compressor, Unstoppable};
use zenpixels::hdr::{ContentLightLevel, MasteringDisplay};

use crate::chunk::write::write_chunk;
use crate::decode::{PhysUnit, PngChromaticities, PngInfo, PngTime, TextChunk};
use crate::error::PngError;
#[allow(unused_imports)]
use whereat::at;

/// Per-image PNG ancillary metadata chunks (`gAMA`, `sRGB`, `cHRM`, `cICP`,
/// `cLLI`, `mDCV`, `pHYs`, `tEXt`/`zTXt`/`iTXt`, `tIME`, and unknown chunks).
///
/// Separate from [`crate::PngEncoderConfig`] so an encoder configuration can be
/// reused cleanly across images while per-image PNG metadata is attached via
/// [`crate::EncodeRequest::with_png_metadata`] (or [`crate::PngEncodeJob::with_png_metadata`]).
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct PngMetadata {
    pub(crate) source_gamma: Option<u32>,
    pub(crate) srgb_intent: Option<u8>,
    pub(crate) chromaticities: Option<PngChromaticities>,
    pub(crate) cicp: Option<Cicp>,
    pub(crate) content_light_level: Option<ContentLightLevel>,
    pub(crate) content_light_level_raw: Option<[u32; 2]>,
    pub(crate) mastering_display: Option<MasteringDisplay>,
    pub(crate) mastering_display_raw: Option<[u8; 24]>,
    pub(crate) pixels_per_unit_x: Option<u32>,
    pub(crate) pixels_per_unit_y: Option<u32>,
    pub(crate) phys_unit: Option<PhysUnit>,
    pub(crate) text_chunks: Vec<TextChunk>,
    pub(crate) last_modified: Option<PngTime>,
    pub(crate) unknown_chunks: Vec<crate::chunk::OwnedAncillaryChunk>,
}

impl PngMetadata {
    /// Create empty PNG metadata (no PNG-specific chunks set).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Initialize color and HDR codes from a decoded [`PngInfo`] for a native
    /// transcode, omitting lower-priority color chunks superseded on read.
    #[must_use]
    pub fn from_info(info: &PngInfo) -> Self {
        let legacy = info.cicp.is_none() && info.icc_profile.is_none();
        Self {
            cicp: info.cicp,
            content_light_level_raw: info.content_light_level_raw,
            mastering_display_raw: info.mastering_display_raw,
            srgb_intent: info.srgb_intent.filter(|_| legacy),
            source_gamma: info
                .source_gamma
                .filter(|_| legacy && info.srgb_intent.is_none()),
            chromaticities: info
                .chromaticities
                .filter(|_| legacy && info.srgb_intent.is_none()),
            ..Self::default()
        }
    }

    /// Set source gamma for `gAMA` chunk (scaled by 100000, e.g. 45455 = 1/2.2).
    #[must_use]
    pub const fn with_source_gamma(mut self, gamma: Option<u32>) -> Self {
        self.source_gamma = gamma;
        self
    }

    /// Set sRGB rendering intent for `sRGB` chunk (`0..=3`).
    #[must_use]
    pub const fn with_srgb_intent(mut self, intent: Option<u8>) -> Self {
        self.srgb_intent = intent;
        self
    }

    /// Set chromaticities for `cHRM` chunk.
    #[must_use]
    pub const fn with_chromaticities(mut self, chrm: Option<PngChromaticities>) -> Self {
        self.chromaticities = chrm;
        self
    }

    /// Set CICP color signaling for `cICP` chunk (PNG-3).
    #[must_use]
    pub const fn with_cicp(mut self, cicp: Option<Cicp>) -> Self {
        self.cicp = cicp;
        self
    }

    /// Set content light level info for `cLLI` chunk (PNG-3 HDR).
    #[must_use]
    pub const fn with_content_light_level(mut self, clli: Option<ContentLightLevel>) -> Self {
        self.content_light_level = clli;
        self.content_light_level_raw = None;
        self
    }

    /// Set exact PNG `cLLI` values `[MaxCLL, MaxFALL]` in 0.0001 cd/m² units.
    #[must_use]
    pub const fn with_content_light_level_raw(mut self, clli: Option<[u32; 2]>) -> Self {
        self.content_light_level_raw = clli;
        self
    }

    /// Set mastering display color volume for `mDCV` chunk (written only alongside `cICP`).
    #[must_use]
    pub const fn with_mastering_display(mut self, mdcv: Option<MasteringDisplay>) -> Self {
        self.mastering_display = mdcv;
        self.mastering_display_raw = None;
        self
    }

    /// Set exact 24-byte PNG `mDCV` payload (written only alongside `cICP`).
    #[must_use]
    pub const fn with_mastering_display_raw(mut self, mdcv: Option<[u8; 24]>) -> Self {
        self.mastering_display_raw = mdcv;
        self
    }

    /// Set physical pixel dimensions (`pHYs` chunk).
    #[must_use]
    pub const fn with_phys(mut self, ppux: u32, ppuy: u32, unit: PhysUnit) -> Self {
        self.pixels_per_unit_x = Some(ppux);
        self.pixels_per_unit_y = Some(ppuy);
        self.phys_unit = Some(unit);
        self
    }

    /// Append an uncompressed text chunk (`tEXt` for Latin-1, `iTXt` for non-Latin-1 UTF-8).
    #[must_use]
    pub fn with_text(mut self, keyword: impl Into<String>, text: impl Into<String>) -> Self {
        self.text_chunks.push(TextChunk {
            keyword: keyword.into(),
            text: text.into(),
            compressed: false,
        });
        self
    }

    /// Append a compressed text chunk (`zTXt` for Latin-1, compressed `iTXt` for UTF-8).
    #[must_use]
    pub fn with_compressed_text(
        mut self,
        keyword: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        self.text_chunks.push(TextChunk {
            keyword: keyword.into(),
            text: text.into(),
            compressed: true,
        });
        self
    }

    /// Append a [`TextChunk`] verbatim (honoring its `compressed` flag).
    #[must_use]
    pub fn with_text_chunk(mut self, chunk: TextChunk) -> Self {
        self.text_chunks.push(chunk);
        self
    }

    /// Replace all text chunks.
    #[must_use]
    pub fn with_text_chunks(mut self, chunks: Vec<TextChunk>) -> Self {
        self.text_chunks = chunks;
        self
    }

    /// Set last modification time (`tIME` chunk).
    #[must_use]
    pub const fn with_last_modified(mut self, time: PngTime) -> Self {
        self.last_modified = Some(time);
        self
    }

    /// Supply ancillary chunks emitted verbatim around image data.
    #[must_use]
    pub fn with_unknown_chunks(mut self, chunks: Vec<crate::chunk::OwnedAncillaryChunk>) -> Self {
        self.unknown_chunks = chunks;
        self
    }

    /// Source gamma (`gAMA`), if set.
    #[inline]
    #[must_use]
    pub const fn source_gamma(&self) -> Option<u32> {
        self.source_gamma
    }

    /// sRGB rendering intent (`sRGB`), if set.
    #[inline]
    #[must_use]
    pub const fn srgb_intent(&self) -> Option<u8> {
        self.srgb_intent
    }

    /// Chromaticities (`cHRM`), if set.
    #[inline]
    #[must_use]
    pub const fn chromaticities(&self) -> Option<PngChromaticities> {
        self.chromaticities
    }

    /// CICP color signaling (`cICP`), if set.
    #[inline]
    #[must_use]
    pub const fn cicp(&self) -> Option<Cicp> {
        self.cicp
    }

    /// Content light level (`cLLI`), if set.
    #[inline]
    #[must_use]
    pub const fn content_light_level(&self) -> Option<ContentLightLevel> {
        self.content_light_level
    }

    /// Raw PNG `cLLI` values `[MaxCLL, MaxFALL]` in 0.0001 cd/m², if set.
    #[inline]
    #[must_use]
    pub const fn content_light_level_raw(&self) -> Option<[u32; 2]> {
        self.content_light_level_raw
    }

    /// Mastering display color volume (`mDCV`), if set.
    #[inline]
    #[must_use]
    pub const fn mastering_display(&self) -> Option<MasteringDisplay> {
        self.mastering_display
    }

    /// Raw 24-byte PNG `mDCV` payload, if set.
    #[inline]
    #[must_use]
    pub const fn mastering_display_raw(&self) -> Option<[u8; 24]> {
        self.mastering_display_raw
    }

    /// Physical pixels per unit X (`pHYs`), if set.
    #[inline]
    #[must_use]
    pub const fn pixels_per_unit_x(&self) -> Option<u32> {
        self.pixels_per_unit_x
    }

    /// Physical pixels per unit Y (`pHYs`), if set.
    #[inline]
    #[must_use]
    pub const fn pixels_per_unit_y(&self) -> Option<u32> {
        self.pixels_per_unit_y
    }

    /// Physical pixel unit (`pHYs`), if set.
    #[inline]
    #[must_use]
    pub const fn phys_unit(&self) -> Option<PhysUnit> {
        self.phys_unit
    }

    /// Configured text chunks.
    #[inline]
    #[must_use]
    pub fn text_chunks(&self) -> &[TextChunk] {
        &self.text_chunks
    }

    /// Last modification time (`tIME`), if set.
    #[inline]
    #[must_use]
    pub const fn last_modified(&self) -> Option<PngTime> {
        self.last_modified
    }

    /// Caller-supplied unknown ancillary chunks.
    #[inline]
    #[must_use]
    pub fn unknown_chunks(&self) -> &[crate::chunk::OwnedAncillaryChunk] {
        &self.unknown_chunks
    }

    /// Overlay `extra` onto `self`, returning a merged `PngMetadata` where fields
    /// set on `extra` override those on `self`.
    #[must_use]
    pub(crate) fn overlay(&self, extra: &Self) -> Self {
        let content_light_level = extra.content_light_level.or(self.content_light_level);
        let content_light_level_raw =
            if extra.content_light_level_raw.is_some() || extra.content_light_level.is_some() {
                extra.content_light_level_raw
            } else {
                self.content_light_level_raw
            };
        let mastering_display = extra.mastering_display.or(self.mastering_display);
        let mastering_display_raw =
            if extra.mastering_display_raw.is_some() || extra.mastering_display.is_some() {
                extra.mastering_display_raw
            } else {
                self.mastering_display_raw
            };
        let text_chunks = if !extra.text_chunks.is_empty() {
            extra.text_chunks.clone()
        } else {
            self.text_chunks.clone()
        };
        let unknown_chunks = if !extra.unknown_chunks.is_empty() {
            extra.unknown_chunks.clone()
        } else {
            self.unknown_chunks.clone()
        };
        Self {
            source_gamma: extra.source_gamma.or(self.source_gamma),
            srgb_intent: extra.srgb_intent.or(self.srgb_intent),
            chromaticities: extra.chromaticities.or(self.chromaticities),
            cicp: extra.cicp.or(self.cicp),
            content_light_level,
            content_light_level_raw,
            mastering_display,
            mastering_display_raw,
            pixels_per_unit_x: extra.pixels_per_unit_x.or(self.pixels_per_unit_x),
            pixels_per_unit_y: extra.pixels_per_unit_y.or(self.pixels_per_unit_y),
            phys_unit: extra.phys_unit.or(self.phys_unit),
            text_chunks,
            last_modified: extra.last_modified.or(self.last_modified),
            unknown_chunks,
        }
    }
}

/// All metadata to embed when writing a PNG file.
///
/// Aggregates both codec-generic metadata (`Metadata`) and PNG-specific
/// color chunks (gAMA, sRGB, cHRM). Constructed by the encode functions.
pub(crate) struct PngWriteMetadata<'a> {
    /// ICC profile, EXIF, XMP from Metadata.
    pub generic: Option<&'a Metadata>,
    /// gAMA chunk value (scaled by 100000, e.g. 45455 = 1/2.2).
    pub source_gamma: Option<u32>,
    /// sRGB rendering intent (0-3).
    pub srgb_intent: Option<u8>,
    /// cHRM chromaticity values.
    pub chromaticities: Option<PngChromaticities>,
    /// cICP color description.
    pub cicp: Option<Cicp>,
    /// Content Light Level (HDR).
    pub content_light_level: Option<ContentLightLevel>,
    /// Exact PNG units; takes precedence over the whole-nit view.
    pub content_light_level_raw: Option<[u32; 2]>,
    /// Mastering Display Color Volume (HDR).
    pub mastering_display: Option<MasteringDisplay>,
    /// Exact PNG payload; overrides the floating-point metadata view.
    pub mastering_display_raw: Option<[u8; 24]>,
    /// Physical pixel dimensions (pHYs).
    pub pixels_per_unit_x: Option<u32>,
    /// Physical pixel dimensions Y (pHYs).
    pub pixels_per_unit_y: Option<u32>,
    /// Unit for physical pixel dimensions.
    pub phys_unit: Option<PhysUnit>,
    /// Text chunks to write (tEXt).
    pub text_chunks: Vec<TextChunk>,
    /// Last modification time (tIME).
    pub last_modified: Option<PngTime>,
    /// Caller-supplied ancillary chunks (`EncodeConfig::unknown_chunks`).
    /// `BeforeIdat` entries are written at the end of [`write_all_metadata`];
    /// `AfterIdat` entries go to [`write_tail_ancillary`], emitted before
    /// `IEND`.
    pub unknown_chunks: &'a [crate::chunk::OwnedAncillaryChunk],
}

impl<'a> PngWriteMetadata<'a> {
    /// Build from Metadata, inheriting cICP/cLLi/mDCV from it.
    pub fn from_metadata(meta: Option<&'a Metadata>) -> Self {
        let (cicp, content_light_level, mastering_display) = meta
            .map(|m| (m.cicp, m.content_light_level, m.mastering_display))
            .unwrap_or((None, None, None));
        Self {
            generic: meta,
            source_gamma: None,
            srgb_intent: None,
            chromaticities: None,
            cicp,
            content_light_level,
            content_light_level_raw: None,
            mastering_display,
            mastering_display_raw: None,
            pixels_per_unit_x: None,
            pixels_per_unit_y: None,
            phys_unit: None,
            text_chunks: Vec::new(),
            last_modified: None,
            unknown_chunks: &[],
        }
    }
}

/// Write all metadata chunks in correct PNG order with PNGv3 precedence.
///
/// PNGv3 precedence for color chunks (highest priority first):
///   cICP > iCCP > sRGB > gAMA/cHRM
///
/// When a higher-priority chunk is present, lower-priority chunks are
/// suppressed in the output to avoid conflicting color signals. Exception:
/// iCCP is kept alongside cICP as a fallback since cICP decoder support
/// is still limited.
///
/// HDR metadata: mDCV is emitted only alongside cICP (PNG-3 §11.3.2.7 requires
/// a cICP chunk to accompany mDCV); cLLi is emitted whenever present. eXIf and
/// XMP always written — they are not color chunks.
///
/// Per PNG spec: sRGB/gAMA/cHRM must come before PLTE and IDAT.
/// iCCP must come before PLTE. cICP/mDCV/cLLi must come before IDAT.
pub(crate) fn write_all_metadata(
    out: &mut Vec<u8>,
    meta: &PngWriteMetadata<'_>,
) -> crate::error::Result<()> {
    let has_cicp = meta.cicp.is_some();
    let has_iccp = meta.generic.is_some_and(|g| g.icc_profile.is_some());
    let has_srgb = meta.srgb_intent.is_some();

    // PNGv3 precedence: cICP > iCCP > sRGB > gAMA/cHRM
    //
    // When cICP present: write cICP + iCCP (fallback), suppress sRGB/gAMA/cHRM
    // When iCCP present (no cICP): write iCCP, suppress sRGB/gAMA/cHRM
    // When sRGB present (no cICP/iCCP): write sRGB, suppress gAMA/cHRM
    // Otherwise: write gAMA and/or cHRM if present
    let write_srgb = has_srgb && !has_cicp && !has_iccp;
    let write_gama_chrm = !has_cicp && !has_iccp && !has_srgb;

    // Validate sRGB intent even if suppressed by higher-priority chunks.
    if let Some(intent) = meta.srgb_intent
        && intent > 3
    {
        return Err(at!(PngError::InvalidInput(alloc::format!(
            "invalid sRGB rendering intent {intent} (must be 0..=3)"
        ))));
    }

    // sRGB rendering intent
    if write_srgb && let Some(intent) = meta.srgb_intent {
        write_srgb_chunk(out, intent)?;
    }

    // gAMA (source gamma) — only when no higher-priority chunk present
    if write_gama_chrm && let Some(gamma) = meta.source_gamma {
        write_gama_chunk(out, gamma)?;
    }

    // cHRM (chromaticities) — only when no higher-priority chunk present
    if write_gama_chrm && let Some(chrm) = &meta.chromaticities {
        write_chrm_chunk(out, chrm)?;
    }

    // iCCP (ICC profile) — written when present, even alongside cICP (as fallback)
    if let Some(generic) = meta.generic
        && let Some(icc) = &generic.icc_profile
    {
        write_iccp_chunk(out, icc)?;
    }

    // cICP (coding-independent code points)
    if let Some(cicp) = &meta.cicp {
        write_cicp_chunk(out, cicp)?;
    }

    // mDCV (mastering display color volume). PNG-3 §11.3.2.7: "a cICP chunk must
    // accompany the use of mDCV" (cICP establishes the primaries/white point that
    // mDCV refines), so suppress a naked mDCV when no cICP is present.
    if has_cicp {
        if let Some(raw) = &meta.mastering_display_raw {
            write_chunk(out, b"mDCV", raw)?;
        } else if let Some(mdcv) = &meta.mastering_display {
            write_mdcv_chunk(out, mdcv)?;
        }
    }

    // cLLi (content light level info) — written whenever present. PNG-3 does not
    // require cICP to accompany cLLi, so it is not gated on cICP.
    let clli = meta.content_light_level_raw.or_else(|| {
        meta.content_light_level.map(|c| {
            [
                u32::from(c.max_content_light_level) * 10_000,
                u32::from(c.max_frame_average_light_level) * 10_000,
            ]
        })
    });
    if let Some(clli) = clli {
        write_clli_chunk(out, clli)?;
    }

    // eXIf — always written
    if let Some(generic) = meta.generic
        && let Some(exif) = &generic.exif
    {
        write_exif_chunk(out, exif)?;
    }

    // iTXt for XMP — always written; validate UTF-8 and absence of NUL bytes
    if let Some(generic) = meta.generic
        && let Some(xmp) = &generic.xmp
    {
        let xmp_str = core::str::from_utf8(xmp).map_err(|_| {
            at!(PngError::InvalidInput(
                "XMP metadata must be valid UTF-8".to_string()
            ))
        })?;
        if xmp_str.as_bytes().contains(&0) {
            return Err(at!(PngError::InvalidInput(
                "XMP metadata must not contain NUL bytes".to_string()
            )));
        }
        if !xmp_str.is_empty() {
            write_itxt_chunk(out, b"XML:com.adobe.xmp", xmp_str, false)?;
        }
    }

    // pHYs (physical pixel dimensions) — must come before IDAT
    if let (Some(ppux), Some(ppuy)) = (meta.pixels_per_unit_x, meta.pixels_per_unit_y) {
        let unit_byte = match meta.phys_unit {
            Some(PhysUnit::Meter) => 1u8,
            _ => 0u8,
        };
        write_phys_chunk(out, ppux, ppuy, unit_byte)?;
    }

    // Text chunks — written before IDAT. Validate keywords per PNG §11.3.4.2 and
    // honor `compressed` (`zTXt` for Latin-1, compressed `iTXt` for UTF-8).
    for tc in &meta.text_chunks {
        let kw_bytes = validate_text_keyword(&tc.keyword)?;
        match (latin1_bytes(&tc.text), tc.compressed) {
            (Some(bytes), false) => write_text_chunk(out, &kw_bytes, &bytes)?,
            (Some(bytes), true) => write_ztxt_chunk(out, &kw_bytes, &bytes)?,
            (None, compressed) => write_itxt_chunk(out, &kw_bytes, &tc.text, compressed)?,
        }
    }

    // tIME (last modification time) — validate calendar ranges
    if let Some(ref t) = meta.last_modified {
        write_time_chunk(out, t)?;
    }

    // Caller-supplied unknown chunks — after zenpng's own metadata, still
    // before PLTE/tRNS/IDAT.
    for c in meta.unknown_chunks {
        if c.position == crate::chunk::AncillaryPosition::BeforeIdat {
            write_chunk(out, &c.tag, &c.data)?;
        }
    }

    Ok(())
}

/// Write caller-supplied `AfterIdat` unknown chunks, in order. Called after
/// image data, before `IEND`, on every encode path (still and animated,
/// one-shot and streaming).
pub(crate) fn write_tail_ancillary(
    out: &mut Vec<u8>,
    meta: &PngWriteMetadata<'_>,
) -> crate::error::Result<()> {
    for c in meta.unknown_chunks {
        if c.position == crate::chunk::AncillaryPosition::AfterIdat {
            write_chunk(out, &c.tag, &c.data)?;
        }
    }
    Ok(())
}

/// Serialize `AfterIdat` unknown chunks for streaming states that drop
/// `PngWriteMetadata` before writing `IEND`.
pub(crate) fn tail_ancillary_bytes(meta: &PngWriteMetadata<'_>) -> crate::error::Result<Vec<u8>> {
    let mut out = Vec::new();
    write_tail_ancillary(&mut out, meta)?;
    Ok(out)
}

// ---- Individual chunk writers ----

fn write_srgb_chunk(out: &mut Vec<u8>, intent: u8) -> crate::error::Result<()> {
    write_chunk(out, b"sRGB", &[intent])
}

fn write_gama_chunk(out: &mut Vec<u8>, gamma: u32) -> crate::error::Result<()> {
    write_chunk(out, b"gAMA", &gamma.to_be_bytes())
}

fn write_chrm_chunk(out: &mut Vec<u8>, chrm: &PngChromaticities) -> crate::error::Result<()> {
    // cHRM: 8 i32 values in order: white_x, white_y, red_x, red_y, green_x, green_y, blue_x, blue_y
    let mut data = [0u8; 32];
    data[0..4].copy_from_slice(&chrm.white_x.to_be_bytes());
    data[4..8].copy_from_slice(&chrm.white_y.to_be_bytes());
    data[8..12].copy_from_slice(&chrm.red_x.to_be_bytes());
    data[12..16].copy_from_slice(&chrm.red_y.to_be_bytes());
    data[16..20].copy_from_slice(&chrm.green_x.to_be_bytes());
    data[20..24].copy_from_slice(&chrm.green_y.to_be_bytes());
    data[24..28].copy_from_slice(&chrm.blue_x.to_be_bytes());
    data[28..32].copy_from_slice(&chrm.blue_y.to_be_bytes());
    write_chunk(out, b"cHRM", &data)
}

fn write_cicp_chunk(out: &mut Vec<u8>, cicp: &Cicp) -> crate::error::Result<()> {
    // cICP: 4 bytes — color_primaries, transfer_function, matrix_coefficients, full_range.
    // PNG-3 §11.3.2.6: "RGB is currently the only supported color model in PNG, and as
    // such Matrix Coefficients shall be set to 0."
    let data = [
        cicp.color_primaries,
        cicp.transfer_characteristics,
        0, // matrix coefficients: shall be 0 for PNG's RGB color model
        if cicp.full_range { 1 } else { 0 },
    ];
    write_chunk(out, b"cICP", &data)
}

fn write_mdcv_chunk(out: &mut Vec<u8>, mdcv: &MasteringDisplay) -> crate::error::Result<()> {
    // mDCV: 6×u16 chromaticities (R, G, B primaries as xy pairs) + 2×u16 white point
    //       + u32 max_luminance + u32 min_luminance = 24 bytes
    let mut data = [0u8; 24];
    let to_u16 = |v: f32| (v / 0.00002).round() as u16;
    let to_u32 = |v: f32| (v / 0.0001).round() as u32;
    for (i, &[x, y]) in mdcv.primaries_xy.iter().enumerate() {
        data[i * 4..i * 4 + 2].copy_from_slice(&to_u16(x).to_be_bytes());
        data[i * 4 + 2..i * 4 + 4].copy_from_slice(&to_u16(y).to_be_bytes());
    }
    data[12..14].copy_from_slice(&to_u16(mdcv.white_point_xy[0]).to_be_bytes());
    data[14..16].copy_from_slice(&to_u16(mdcv.white_point_xy[1]).to_be_bytes());
    data[16..20].copy_from_slice(&to_u32(mdcv.max_luminance).to_be_bytes());
    data[20..24].copy_from_slice(&to_u32(mdcv.min_luminance).to_be_bytes());
    write_chunk(out, b"mDCV", &data)
}

fn write_clli_chunk(out: &mut Vec<u8>, [max_cll, max_fall]: [u32; 2]) -> crate::error::Result<()> {
    let mut data = [0u8; 8];
    data[0..4].copy_from_slice(&max_cll.to_be_bytes());
    data[4..8].copy_from_slice(&max_fall.to_be_bytes());
    write_chunk(out, b"cLLI", &data)
}

fn compress_zlib_metadata(payload: &[u8], label: &str) -> crate::error::Result<Vec<u8>> {
    let level = CompressionLevel::new(9);
    let mut compressor = Compressor::new(level);
    let bound = Compressor::zlib_compress_bound(payload.len());
    let mut compressed = Vec::new();
    compressed
        .try_reserve_exact(bound)
        .map_err(|e| at!(PngError::OutOfMemory(e.to_string())))?;
    compressed.resize(bound, 0u8);
    let compressed_len = compressor
        .zlib_compress(payload, &mut compressed, Unstoppable)
        .map_err(|e| {
            at!(PngError::Internal(
                zencodec::errors::InternalKind::Dependency,
                alloc::format!("{label} compression failed: {e}")
            ))
        })?;
    compressed.truncate(compressed_len);
    Ok(compressed)
}

fn write_iccp_chunk(out: &mut Vec<u8>, icc_profile: &[u8]) -> crate::error::Result<()> {
    // iCCP: keyword "ICC Profile" + null + compression_method(0) + zlib-compressed profile
    let keyword = b"ICC Profile\0";
    let compressed = compress_zlib_metadata(icc_profile, "ICC")?;

    let mut chunk_data = Vec::new();
    chunk_data
        .try_reserve_exact(keyword.len() + 1 + compressed.len())
        .map_err(|e| at!(PngError::OutOfMemory(e.to_string())))?;
    chunk_data.extend_from_slice(keyword);
    chunk_data.push(0); // compression method: zlib
    chunk_data.extend_from_slice(&compressed);

    write_chunk(out, b"iCCP", &chunk_data)
}

fn write_exif_chunk(out: &mut Vec<u8>, exif: &[u8]) -> crate::error::Result<()> {
    write_chunk(out, b"eXIf", exif)
}

fn write_phys_chunk(out: &mut Vec<u8>, ppux: u32, ppuy: u32, unit: u8) -> crate::error::Result<()> {
    let mut data = [0u8; 9];
    data[0..4].copy_from_slice(&ppux.to_be_bytes());
    data[4..8].copy_from_slice(&ppuy.to_be_bytes());
    data[8] = unit;
    write_chunk(out, b"pHYs", &data)
}

/// Validate a PNG text keyword per PNG spec §11.3.4.2 and return its Latin-1 bytes.
///
/// Rules: 1..=79 Latin-1 characters in `0x20..=0x7E` or `0xA1..=0xFF`, no leading
/// or trailing spaces, and no consecutive spaces.
fn validate_text_keyword(keyword: &str) -> crate::error::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(keyword.len().min(79));
    let mut prev_space = false;
    for ch in keyword.chars() {
        let Ok(b) = u8::try_from(u32::from(ch)) else {
            return Err(at!(PngError::InvalidInput(alloc::format!(
                "PNG text keyword {keyword:?} contains non-Latin-1 character"
            ))));
        };
        let valid = matches!(b, 0x20..=0x7E | 0xA1..=0xFF);
        if !valid {
            return Err(at!(PngError::InvalidInput(alloc::format!(
                "PNG text keyword {keyword:?} contains invalid byte 0x{b:02X}"
            ))));
        }
        if b == 0x20 && prev_space {
            return Err(at!(PngError::InvalidInput(alloc::format!(
                "PNG text keyword {keyword:?} contains consecutive spaces"
            ))));
        }
        prev_space = b == 0x20;
        bytes.push(b);
    }
    if bytes.is_empty() || bytes.len() > 79 {
        return Err(at!(PngError::InvalidInput(alloc::format!(
            "PNG text keyword length {} must be in 1..=79 bytes",
            bytes.len()
        ))));
    }
    if bytes[0] == 0x20 || *bytes.last().unwrap() == 0x20 {
        return Err(at!(PngError::InvalidInput(alloc::format!(
            "PNG text keyword {keyword:?} must not have leading or trailing spaces"
        ))));
    }
    Ok(bytes)
}

/// The text as Latin-1 (ISO 8859-1) bytes, or `None` if a character falls outside it.
fn latin1_bytes(text: &str) -> Option<Vec<u8>> {
    text.chars()
        .map(|c| u8::try_from(u32::from(c)).ok())
        .collect()
}

fn write_text_chunk(
    out: &mut Vec<u8>,
    keyword: &[u8],
    latin1_text: &[u8],
) -> crate::error::Result<()> {
    // tEXt: keyword + NUL + Latin-1 text.
    let mut chunk_data = Vec::new();
    chunk_data
        .try_reserve_exact(keyword.len() + 1 + latin1_text.len())
        .map_err(|e| at!(PngError::OutOfMemory(e.to_string())))?;
    chunk_data.extend_from_slice(keyword);
    chunk_data.push(0);
    chunk_data.extend_from_slice(latin1_text);
    write_chunk(out, b"tEXt", &chunk_data)
}

fn write_ztxt_chunk(
    out: &mut Vec<u8>,
    keyword: &[u8],
    latin1_text: &[u8],
) -> crate::error::Result<()> {
    // zTXt: keyword + NUL + compression_method(0) + zlib-compressed Latin-1 text.
    let compressed = compress_zlib_metadata(latin1_text, "zTXt")?;
    let mut chunk_data = Vec::new();
    chunk_data
        .try_reserve_exact(keyword.len() + 2 + compressed.len())
        .map_err(|e| at!(PngError::OutOfMemory(e.to_string())))?;
    chunk_data.extend_from_slice(keyword);
    chunk_data.push(0);
    chunk_data.push(0); // compression method: zlib
    chunk_data.extend_from_slice(&compressed);
    write_chunk(out, b"zTXt", &chunk_data)
}

fn write_time_chunk(out: &mut Vec<u8>, t: &PngTime) -> crate::error::Result<()> {
    if !(1..=12).contains(&t.month)
        || !(1..=31).contains(&t.day)
        || t.hour > 23
        || t.minute > 59
        || t.second > 60
    {
        return Err(at!(PngError::InvalidInput(alloc::format!(
            "invalid PNG tIME value {:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            t.year,
            t.month,
            t.day,
            t.hour,
            t.minute,
            t.second
        ))));
    }
    let mut data = [0u8; 7];
    data[0..2].copy_from_slice(&t.year.to_be_bytes());
    data[2] = t.month;
    data[3] = t.day;
    data[4] = t.hour;
    data[5] = t.minute;
    data[6] = t.second;
    write_chunk(out, b"tIME", &data)
}

fn write_itxt_chunk(
    out: &mut Vec<u8>,
    keyword: &[u8],
    text: &str,
    compressed: bool,
) -> crate::error::Result<()> {
    // iTXt: keyword + NUL + compression_flag + compression_method(0)
    //       + language_tag("") + NUL + translated_keyword("") + NUL + text
    let payload: alloc::borrow::Cow<'_, [u8]> = if compressed {
        alloc::borrow::Cow::Owned(compress_zlib_metadata(text.as_bytes(), "iTXt")?)
    } else {
        alloc::borrow::Cow::Borrowed(text.as_bytes())
    };
    let mut chunk_data = Vec::new();
    chunk_data
        .try_reserve_exact(keyword.len() + 5 + payload.len())
        .map_err(|e| at!(PngError::OutOfMemory(e.to_string())))?;
    chunk_data.extend_from_slice(keyword);
    chunk_data.push(0); // null separator
    chunk_data.push(u8::from(compressed)); // compression flag
    chunk_data.push(0); // compression method: zlib
    chunk_data.push(0); // empty language tag + null
    chunk_data.push(0); // empty translated keyword + null
    chunk_data.extend_from_slice(&payload);

    write_chunk(out, b"iTXt", &chunk_data)
}

pub(crate) fn metadata_size_estimate(meta: &PngWriteMetadata<'_>) -> usize {
    let mut size = 0;
    let has_cicp = meta.cicp.is_some();
    let has_iccp = meta.generic.is_some_and(|g| g.icc_profile.is_some());
    let has_srgb = meta.srgb_intent.is_some();

    if let Some(generic) = meta.generic {
        if let Some(ref icc) = generic.icc_profile {
            size += 12 + 13 + icc.len() / 2;
        }
        if let Some(ref exif) = generic.exif {
            size += 12 + exif.len();
        }
        if let Some(ref xmp) = generic.xmp {
            size += 12 + 25 + xmp.len();
        }
    }
    // PNGv3 precedence: cICP > iCCP > sRGB > gAMA/cHRM
    if has_srgb && !has_cicp && !has_iccp {
        size += 13; // sRGB(1) + 12 overhead
    }
    if !has_cicp && !has_iccp && !has_srgb {
        if meta.source_gamma.is_some() {
            size += 16; // gAMA(4) + 12
        }
        if meta.chromaticities.is_some() {
            size += 44; // cHRM(32) + 12
        }
    }
    if has_cicp {
        size += 16; // cICP(4) + 12
    }
    if has_cicp && (meta.mastering_display_raw.is_some() || meta.mastering_display.is_some()) {
        size += 36;
    }
    if meta.content_light_level_raw.is_some() || meta.content_light_level.is_some() {
        size += 20;
    }
    if meta.pixels_per_unit_x.is_some() && meta.pixels_per_unit_y.is_some() {
        size += 12 + 9; // pHYs
    }
    for tc in &meta.text_chunks {
        // iTXt adds four bytes to tEXt's layout; Latin-1 is never longer than UTF-8.
        size += 12 + tc.keyword.len() + 5 + tc.text.len();
    }
    if meta.last_modified.is_some() {
        size += 12 + 7; // tIME
    }
    for c in meta.unknown_chunks {
        size += 12 + c.data.len();
    }
    size
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Walk the length-prefixed chunk stream emitted by [`write_all_metadata`]
    /// (each chunk is `[len:u32][type:4][data:len][crc:u32]`) and return the data
    /// of the first chunk of type `ty`, if present. Proper walking avoids the false
    /// positives a raw byte-window scan would hit on length/CRC bytes.
    fn find_chunk<'a>(mut s: &'a [u8], ty: &[u8; 4]) -> Option<&'a [u8]> {
        while s.len() >= 12 {
            let len = u32::from_be_bytes(s[0..4].try_into().unwrap()) as usize;
            if s.len() < 12 + len {
                break;
            }
            if &s[4..8] == ty {
                return Some(&s[8..8 + len]);
            }
            s = &s[12 + len..];
        }
        None
    }

    fn sample_mdcv() -> MasteringDisplay {
        // BT.2020-ish primaries, D65 white, 1000 / 0.005 cd/m². The values are
        // arbitrary; these tests assert chunk presence and the cICP bytes, not the
        // mDCV scaling (which `decoder::mod` round-trip tests already cover).
        MasteringDisplay::new(
            [[0.708, 0.292], [0.170, 0.797], [0.131, 0.046]],
            [0.3127, 0.3290],
            1000.0,
            0.005,
        )
    }

    fn write(meta: &Metadata) -> Vec<u8> {
        let wm = PngWriteMetadata::from_metadata(Some(meta));
        let mut out = Vec::new();
        write_all_metadata(&mut out, &wm).unwrap();
        out
    }

    #[test]
    fn mdcv_suppressed_without_cicp() {
        // PNG-3 §11.3.2.7: mDCV requires an accompanying cICP. With no cICP, a
        // mastering-display value must NOT produce a naked mDCV chunk.
        let out = write(&Metadata::none().with_mastering_display(sample_mdcv()));
        assert!(
            find_chunk(&out, b"mDCV").is_none(),
            "mDCV must be suppressed when no cICP is present"
        );
        assert!(find_chunk(&out, b"cICP").is_none());
    }

    #[test]
    fn mdcv_written_with_cicp() {
        // With cICP present, mDCV is emitted as before.
        let out = write(
            &Metadata::none()
                .with_cicp(Cicp::new(9, 16, 0, true))
                .with_mastering_display(sample_mdcv()),
        );
        assert!(find_chunk(&out, b"cICP").is_some());
        assert!(
            find_chunk(&out, b"mDCV").is_some(),
            "mDCV must be written alongside cICP"
        );
    }

    #[test]
    fn clli_written_without_cicp() {
        // cLLi does not require cICP and must still be written on its own.
        let out =
            write(&Metadata::none().with_content_light_level(ContentLightLevel::new(1000, 400)));
        assert!(
            find_chunk(&out, b"cLLI").is_some(),
            "cLLi stands alone and must be written without cICP"
        );
    }

    #[test]
    fn cicp_matrix_coefficients_forced_to_zero() {
        // PNG-3 §11.3.2.6: Matrix Coefficients shall be 0. A source CICP carrying a
        // non-zero (Y′CbCr-style) matrix-coefficients value must be clamped to 0 in
        // the written chunk; the other three fields are preserved verbatim.
        let out = write(&Metadata::none().with_cicp(Cicp::new(9, 16, 9, true))); // MC = 9
        let data = find_chunk(&out, b"cICP").expect("cICP must be written");
        assert_eq!(data.len(), 4);
        assert_eq!(data[0], 9, "color primaries preserved");
        assert_eq!(data[1], 16, "transfer function preserved");
        assert_eq!(data[2], 0, "matrix coefficients must be forced to 0");
        assert_eq!(data[3], 1, "full-range flag preserved");
    }
}
