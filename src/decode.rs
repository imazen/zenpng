//! PNG decoding and probing.

use alloc::string::String;
use alloc::vec::Vec;
use how_far::Pulse;
use zencodec::Cicp;
use zenpixels::PixelBuf;
use zenpixels::hdr::{ContentLightLevel, MasteringDisplay};

use crate::error::PngError;
#[allow(unused_imports)]
use whereat::at;

/// Physical pixel dimensions unit (pHYs chunk).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PhysUnit {
    /// Unit is unknown (aspect ratio only).
    Unknown,
    /// Pixels per meter.
    Meter,
}

/// A text chunk from tEXt or zTXt.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TextChunk {
    /// Latin-1 keyword (1-79 bytes). Standard keywords include "Title",
    /// "Author", "Description", "Copyright", "Creation Time", "Software",
    /// "Disclaimer", "Warning", "Source", "Comment".
    pub keyword: String,
    /// Text value (Latin-1 for tEXt/zTXt, decoded to UTF-8 on best-effort).
    pub text: String,
    /// Whether this chunk was zTXt (compressed) rather than tEXt.
    pub compressed: bool,
}

/// Background color from bKGD chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PngBackground {
    /// Palette index (color type 3).
    Indexed(u8),
    /// Grayscale value (color types 0, 4). 16-bit range.
    Gray(u16),
    /// RGB value (color types 2, 6). 16-bit range per channel.
    Rgb(u16, u16, u16),
}

/// Last modification time from tIME chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PngTime {
    /// Year (e.g. 2026). Full four-digit year.
    pub year: u16,
    /// Month (1-12).
    pub month: u8,
    /// Day (1-31).
    pub day: u8,
    /// Hour (0-23).
    pub hour: u8,
    /// Minute (0-59).
    pub minute: u8,
    /// Second (0-60, 60 for leap second).
    pub second: u8,
}

/// Significant bits per channel from sBIT chunk.
///
/// Indicates the original precision of the image data before it was
/// scaled to the PNG bit depth. For example, a 5-bit-per-channel image
/// stored in 8-bit PNG channels would have `sBIT` values of 5.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SignificantBits {
    /// Grayscale: significant bits in the gray channel.
    Gray(u8),
    /// RGB: significant bits per channel (r, g, b).
    Rgb(u8, u8, u8),
    /// Grayscale + alpha: significant bits in gray and alpha channels.
    GrayAlpha(u8, u8),
    /// RGBA: significant bits per channel (r, g, b, a).
    Rgba(u8, u8, u8, u8),
}

/// PNG chromaticity values (cHRM chunk).
///
/// All values are scaled by 100000, matching the PNG spec's `ScaledFloat`.
/// For example, the sRGB red primary (0.64, 0.33) is stored as (64000, 33000).
///
/// Values are signed (`i32`) to support wide-gamut color spaces with
/// imaginary primaries (e.g., ACES AP1), as allowed by libpng 1.6.44+.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PngChromaticities {
    /// White point x (scaled by 100000).
    pub white_x: i32,
    /// White point y (scaled by 100000).
    pub white_y: i32,
    /// Red primary x (scaled by 100000).
    pub red_x: i32,
    /// Red primary y (scaled by 100000).
    pub red_y: i32,
    /// Green primary x (scaled by 100000).
    pub green_x: i32,
    /// Green primary y (scaled by 100000).
    pub green_y: i32,
    /// Blue primary x (scaled by 100000).
    pub blue_x: i32,
    /// Blue primary y (scaled by 100000).
    pub blue_y: i32,
}

/// PNG image metadata from probing.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct PngInfo {
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
    /// Whether the image has an alpha channel.
    pub has_alpha: bool,
    /// What kind of image sequence the file contains.
    pub sequence: zencodec::ImageSequence,
    /// Source bit depth per channel (before any transformations).
    pub bit_depth: u8,
    /// PNG color type from IHDR.
    pub color_type: crate::ColorType,
    /// Embedded ICC color profile.
    pub icc_profile: Option<Vec<u8>>,
    /// Embedded EXIF metadata.
    pub exif: Option<Vec<u8>>,
    /// Embedded XMP metadata.
    pub xmp: Option<Vec<u8>>,
    /// Source gamma from gAMA chunk (scaled by 100000, e.g. 45455 = 1/2.2).
    pub source_gamma: Option<u32>,
    /// sRGB rendering intent from sRGB chunk.
    /// 0=Perceptual, 1=RelativeColorimetric, 2=Saturation, 3=AbsoluteColorimetric.
    pub srgb_intent: Option<u8>,
    /// Chromaticities from cHRM chunk.
    pub chromaticities: Option<PngChromaticities>,
    /// CICP color description from cICP chunk.
    pub cicp: Option<Cicp>,
    /// Whole-nit compatibility view of `cLLI` (fractional nits truncated,
    /// values above 65535 nits capped). Use the raw field for exact metadata.
    pub content_light_level: Option<ContentLightLevel>,
    /// Exact PNG `cLLI`: `[MaxCLL, MaxFALL]` in 0.0001 cd/m² units.
    /// Zero means unknown. No float conversion, rounding or clamping.
    pub content_light_level_raw: Option<[u32; 2]>,
    /// Mastering display color volume from mDCV chunk (HDR).
    pub mastering_display: Option<MasteringDisplay>,
    /// Exact 24-byte PNG `mDCV` payload, for metadata-preserving transcodes.
    /// Keeps integer chromaticities and luminances without float conversion.
    pub mastering_display_raw: Option<[u8; 24]>,
    /// Physical pixel dimensions X (pHYs chunk).
    pub pixels_per_unit_x: Option<u32>,
    /// Physical pixel dimensions Y (pHYs chunk).
    pub pixels_per_unit_y: Option<u32>,
    /// Unit for physical pixel dimensions.
    pub phys_unit: Option<PhysUnit>,
    /// Text chunks (tEXt and zTXt). Excludes XMP (extracted separately).
    pub text_chunks: Vec<TextChunk>,
    /// Background color from bKGD chunk.
    pub background: Option<PngBackground>,
    /// Last modification time from tIME chunk.
    pub last_modified: Option<PngTime>,
    /// Significant bits per channel from sBIT chunk.
    pub significant_bits: Option<SignificantBits>,
    /// Whether the image uses Adam7 interlacing.
    pub interlaced: bool,
    /// Number of entries in the PLTE chunk, if present. `None` for
    /// non-indexed images with no palette.
    pub palette_size: Option<u16>,
    /// Total bytes of IDAT/fdAT chunk payloads in the source file.
    ///
    /// Populated by the decoder while walking chunks; used to compute the
    /// compression ratio reported by [`crate::detect::PngProbe`].
    pub compressed_data_size: u64,
    /// First creating-tool string extracted from `Software`/`Creator`/`Comment`
    /// tEXt chunks or `Software`/`Creator` iTXt chunks, matching the rules
    /// used by [`crate::detect::probe`]. `None` if no such chunk is present.
    pub creating_tool: Option<alloc::string::String>,
    /// Ancillary chunks the decoder did not interpret, in file order, each
    /// with its position relative to `IDAT` and the PNG safe-to-copy bit on
    /// [`crate::OwnedAncillaryChunk::is_safe_to_copy`]. APNG frame-stream
    /// structure (`fcTL`/`fdAT`) and the `iDOT` decode hint are never
    /// reported.
    ///
    /// Empty unless the decode config opted in with
    /// [`PngDecoderConfig::with_collect_unknown_chunks`]; [`crate::probe`]
    /// never fills it. PNG-3 copy policy stays with the caller: after
    /// changes to critical image data, entries may be re-emitted — for
    /// example through [`PngMetadata::with_unknown_chunks`](crate::PngMetadata::with_unknown_chunks)
    /// — only when safe-to-copy, each on its original side of `IDAT`.
    pub unknown_chunks: Vec<crate::OwnedAncillaryChunk>,
}

/// Non-fatal issues detected during PNG decoding.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PngWarning {
    /// Both sRGB and cICP chunks present (conflicting color space signals).
    SrgbCicpConflict,
    /// Both iCCP and sRGB chunks present (redundant/conflicting).
    IccpSrgbConflict,
    /// Both cICP and iCCP chunks present (conflicting color space signals).
    CicpIccpConflict,
    /// Both cICP and cHRM chunks present (cICP supersedes primaries).
    CicpChrmConflict,
    /// sRGB chunk present but gAMA value is not the expected 45455.
    SrgbGamaMismatch {
        /// The actual gamma value found in the gAMA chunk.
        actual_gamma: u32,
    },
    /// sRGB chunk present but cHRM values don't match standard sRGB primaries.
    SrgbChrmMismatch,
    /// The zlib decompression checksum (Adler-32) mismatched but was tolerated.
    DecompressionChecksumSkipped,
    /// An ancillary chunk was discarded because its CRC did not match.
    AncillaryCrcMismatch {
        /// The four-byte PNG chunk type.
        chunk_type: [u8; 4],
        /// Offset of the chunk's length field, measured from the PNG signature.
        offset: usize,
    },
    /// The iCCP chunk could not be parsed or its profile could not be inflated.
    InvalidIccProfile,
}

/// PNG decode output.
#[derive(Debug)]
#[non_exhaustive]
pub struct PngDecodeOutput {
    /// Decoded pixel data.
    pub pixels: PixelBuf,
    /// Image metadata.
    pub info: PngInfo,
    /// Non-fatal warnings detected during decoding.
    pub warnings: Vec<PngWarning>,
}

/// Decode configuration for PNG operations.
///
/// Controls resource limits, checksum verification, thread budget, and unknown
/// chunk collection. Also implements [`zencodec::decode::DecoderConfig`].
///
/// The default is safe for general use: 120 MP pixel count and 4 GiB memory
/// limits, with fast checksum handling (Adler-32 and critical CRC-32 skipped).
/// Use [`PngDecoderConfig::strict()`] to verify checksums while retaining the
/// 120 MP / 4 GiB safety limits.
///
/// # Examples
///
/// ```no_run
/// use zenpng::PngDecoderConfig;
///
/// let config = PngDecoderConfig::strict()
///     .with_max_pixels(100_000_000);
/// let data: &[u8] = &[];
/// let output = config.decode_request().decode(data)?;
/// # Ok::<(), whereat::At<zenpng::PngError>>(())
/// ```
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct PngDecoderConfig {
    /// Resource limits and threading/allocation preferences (single source of truth).
    pub(crate) limits: zencodec::ResourceLimits,
    /// Skip zlib Adler-32 checksum verification (still computed for reporting).
    pub(crate) skip_decompression_checksum: bool,
    /// Skip CRC verification on critical chunks (IHDR, PLTE, IDAT).
    pub(crate) skip_critical_chunk_crc: bool,
    /// Thread budget for decoding (`0` = automatic, `1` = calling thread only, `N > 1` = cap).
    pub(crate) max_threads: usize,
    /// Collect uninterpreted ancillary chunks into [`PngInfo::unknown_chunks`].
    pub(crate) collect_unknown_chunks: bool,
}

/// Short alias for [`PngDecoderConfig`].
pub type DecoderConfig = PngDecoderConfig;

impl PngDecoderConfig {
    /// Default maximum pixel count: 120 million.
    ///
    /// Covers all displays through 8K and current camera sensors — 108 MP phone
    /// cameras are common, so the cap is set above them (120 MP) rather than at
    /// 100 MP, which would reject those photos.
    pub const DEFAULT_MAX_PIXELS: u64 = 120_000_000;

    /// Default maximum memory: 4 GiB.
    ///
    /// 120 MP × RGBA8 = 480 MB, × RGBA16 = 960 MB — both well within this limit.
    pub const DEFAULT_MAX_MEMORY: u64 = 4 * 1024 * 1024 * 1024;

    /// Create a default PNG decoder config (120 MP / 4 GiB limits, fast checksums).
    #[must_use]
    pub fn new() -> Self {
        Self {
            limits: zencodec::ResourceLimits::none()
                .with_max_pixels(Self::DEFAULT_MAX_PIXELS)
                .with_max_memory(Self::DEFAULT_MAX_MEMORY),
            skip_decompression_checksum: true,
            skip_critical_chunk_crc: true,
            max_threads: 0,
            collect_unknown_chunks: false,
        }
    }

    /// Strict checksums with safe resource limits (120 MP / 4 GiB).
    ///
    /// Verifies both zlib Adler-32 and critical chunk CRC-32 while preserving
    /// default DoS protections.
    #[must_use]
    pub fn strict() -> Self {
        Self {
            limits: zencodec::ResourceLimits::none()
                .with_max_pixels(Self::DEFAULT_MAX_PIXELS)
                .with_max_memory(Self::DEFAULT_MAX_MEMORY),
            skip_decompression_checksum: false,
            skip_critical_chunk_crc: false,
            max_threads: 0,
            collect_unknown_chunks: false,
        }
    }

    /// No resource limits, no checksum verification.
    ///
    /// # Server safety — removes ALL DoS protection
    ///
    /// `max_pixels` and `max_memory_bytes` are `None`, so decoding will attempt
    /// to allocate whatever a (possibly malicious) IHDR advertises — bounded
    /// only by `usize`-overflow rejection — and `decode_apng` accumulates up to
    /// 65 535 canvas-sized frames with **no** cumulative cap. **Do not hand
    /// this config untrusted input.** Use [`default`](Self::default) or
    /// [`strict`](Self::strict) for servers.
    #[must_use]
    pub fn unlimited() -> Self {
        Self {
            limits: zencodec::ResourceLimits::none(),
            skip_decompression_checksum: true,
            skip_critical_chunk_crc: true,
            max_threads: 0,
            collect_unknown_chunks: false,
        }
    }

    /// Set maximum pixel count (width × height).
    #[must_use]
    pub fn with_max_pixels(mut self, max: u64) -> Self {
        self.limits = self.limits.with_max_pixels(max);
        self
    }

    /// Set maximum memory allocation in bytes.
    #[must_use]
    pub fn with_max_memory(mut self, max: u64) -> Self {
        self.limits = self.limits.with_max_memory(max);
        self
    }

    /// Enable or disable verification of both Adler-32 and critical chunk CRC-32 checksums.
    #[must_use]
    pub const fn with_verify_checksums(mut self, verify: bool) -> Self {
        self.skip_decompression_checksum = !verify;
        self.skip_critical_chunk_crc = !verify;
        self
    }

    /// Skip zlib decompression checksum (Adler-32) verification.
    ///
    /// When true, corrupt checksums produce a [`PngWarning::DecompressionChecksumSkipped`]
    /// instead of an error. Pixels are still decompressed and returned.
    #[must_use]
    pub const fn with_skip_decompression_checksum(mut self, skip: bool) -> Self {
        self.skip_decompression_checksum = skip;
        self
    }

    /// Skip CRC verification on critical PNG chunks.
    ///
    /// When true (the default), CRC-32 is not computed or verified.
    #[must_use]
    pub const fn with_skip_critical_chunk_crc(mut self, skip: bool) -> Self {
        self.skip_critical_chunk_crc = skip;
        self
    }

    /// Set the decode thread budget (`0` = automatic, `1` = calling thread only, `N > 1` = cap).
    #[must_use]
    pub const fn with_max_threads(mut self, max_threads: usize) -> Self {
        self.max_threads = max_threads;
        self
    }

    /// Select sequential or automatic parallel decoding.
    ///
    /// A [`ResourceLimits::with_threading`](zencodec::ResourceLimits::with_threading)
    /// override on a [`PngDecodeJob`](crate::PngDecodeJob) takes precedence when set.
    #[must_use]
    pub fn with_threading(mut self, policy: zencodec::ThreadingPolicy) -> Self {
        self.limits = self.limits.with_threading(policy);
        self
    }

    /// Collect ancillary chunks the decoder does not interpret into
    /// [`PngInfo::unknown_chunks`].
    ///
    /// Default off: collection keeps a verbatim copy of each uninterpreted
    /// chunk's payload. Leave it off for untrusted input unless the extra
    /// payload storage is wanted. [`crate::probe`] never fills the list.
    #[must_use]
    pub const fn with_collect_unknown_chunks(mut self, collect: bool) -> Self {
        self.collect_unknown_chunks = collect;
        self
    }

    /// Maximum total pixels (width × height), if configured.
    #[inline]
    #[must_use]
    pub const fn max_pixels(&self) -> Option<u64> {
        self.limits.max_pixels
    }

    /// Maximum memory allocation in bytes, if configured.
    #[inline]
    #[must_use]
    pub const fn max_memory_bytes(&self) -> Option<u64> {
        self.limits.max_memory_bytes
    }

    /// Whether both Adler-32 and critical chunk CRC-32 checksums are verified.
    #[inline]
    #[must_use]
    pub const fn verify_checksums(&self) -> bool {
        !self.skip_decompression_checksum && !self.skip_critical_chunk_crc
    }

    /// Whether zlib Adler-32 checksum verification is skipped.
    #[inline]
    #[must_use]
    pub const fn skip_decompression_checksum(&self) -> bool {
        self.skip_decompression_checksum
    }

    /// Whether critical chunk CRC-32 verification is skipped.
    #[inline]
    #[must_use]
    pub const fn skip_critical_chunk_crc(&self) -> bool {
        self.skip_critical_chunk_crc
    }

    /// Effective decode thread budget (`0` = automatic, `1` = sequential, `N > 1` = cap).
    #[inline]
    #[must_use]
    pub fn max_threads(&self) -> usize {
        self.effective_max_threads()
    }

    /// Whether uninterpreted ancillary chunks are collected into [`PngInfo::unknown_chunks`].
    #[inline]
    #[must_use]
    pub const fn collect_unknown_chunks(&self) -> bool {
        self.collect_unknown_chunks
    }

    /// Start a per-call [`DecodeRequest`] borrowing this configuration.
    #[inline]
    #[must_use]
    pub const fn decode_request(&self) -> DecodeRequest<'_> {
        DecodeRequest::new(self)
    }

    #[inline]
    pub(crate) fn alloc_pref(&self) -> zencodec::resources::AllocPreference {
        self.limits.prefer_fallible_allocations
    }

    #[inline]
    pub(crate) fn effective_max_threads(&self) -> usize {
        if !self.limits.threading().is_parallel() {
            1
        } else {
            self.max_threads
        }
    }

    pub(crate) fn with_job_overrides(
        &self,
        limits: Option<&zencodec::ResourceLimits>,
        policy: Option<&zencodec::decode::DecodePolicy>,
    ) -> Self {
        let mut cfg = self.clone();
        if let Some(l) = limits {
            cfg.limits = *l;
        }
        if policy.is_some_and(|p| p.strict == Some(true)) {
            cfg.skip_critical_chunk_crc = false;
            cfg.skip_decompression_checksum = false;
        }
        cfg
    }

    pub(crate) fn validate(
        &self,
        width: u32,
        height: u32,
        bytes_per_pixel: u32,
    ) -> crate::error::Result<()> {
        if let Some(max_px) = self.limits.max_pixels {
            let pixels = width as u64 * height as u64;
            if pixels > max_px {
                return Err(at!(PngError::LimitExceeded(
                    zencodec::LimitExceeded::Pixels {
                        actual: pixels,
                        max: max_px,
                    }
                )));
            }
        }
        if let Some(max_mem) = self.limits.max_memory_bytes {
            let estimated = width as u64 * height as u64 * bytes_per_pixel as u64;
            if estimated > max_mem {
                return Err(at!(PngError::LimitExceeded(
                    zencodec::LimitExceeded::Memory {
                        actual: estimated,
                        max: max_mem,
                    }
                )));
            }
        }
        Ok(())
    }
}

impl Default for PngDecoderConfig {
    fn default() -> Self {
        Self::new()
    }
}

/// Per-call PNG decode request borrowing a [`PngDecoderConfig`] and optional [`Pulse`].
#[derive(Clone, Copy)]
pub struct DecodeRequest<'a> {
    config: &'a PngDecoderConfig,
    pulse: Option<&'a dyn Pulse>,
}

impl<'a> DecodeRequest<'a> {
    /// Construct a decode request using `config`.
    #[inline]
    #[must_use]
    pub const fn new(config: &'a PngDecoderConfig) -> Self {
        Self {
            config,
            pulse: None,
        }
    }

    /// Attach a cooperative cancellation and progress pulse for this call.
    #[inline]
    #[must_use]
    pub const fn with_pulse(mut self, pulse: &'a dyn Pulse) -> Self {
        self.pulse = Some(pulse);
        self
    }

    /// Probe PNG metadata without decoding pixels, honoring this config's CRC policy and pulse.
    pub fn probe(self, data: &[u8]) -> crate::error::Result<PngInfo> {
        self.pulse
            .unwrap_or(&how_far::NoPulse)
            .check()
            .map_err(|e| at!(PngError::from(e)))?;
        crate::decoder::probe_png_with(data, self.config.skip_critical_chunk_crc)
    }

    /// Decode a PNG to its native pixel format and metadata.
    pub fn decode(self, data: &[u8]) -> crate::error::Result<PngDecodeOutput> {
        decode_with(data, self.config, self.pulse)
    }

    /// Decode a PNG to packed, straight-alpha sRGB RGBA8 pixels.
    pub fn decode_rgba8(self, data: &[u8]) -> crate::error::Result<PixelBuf> {
        let decoded = decode_with(data, self.config, self.pulse)?;
        let rgba = crate::codec::convert_to(&decoded.pixels, zenpixels::PixelFormat::RGBA8_SRGB)
            .map_err(crate::error::invalid_buffer)?;
        self.pulse
            .unwrap_or(&how_far::NoPulse)
            .check()
            .map_err(|error| whereat::at!(crate::error::PngError::from(error)))?;
        Ok(rgba)
    }

    /// Decode an APNG with full compositing, returning canvas-sized frames.
    pub fn decode_apng(self, data: &[u8]) -> crate::error::Result<ApngDecodeOutput> {
        decode_apng_with(data, self.config, self.pulse)
    }
}

/// Probe PNG metadata without decoding pixels (default config).
pub fn probe(data: &[u8]) -> crate::error::Result<PngInfo> {
    crate::decoder::probe_png(data)
}

/// Decode a PNG to native pixels using default safe limits (120 MP / 4 GiB).
///
/// For custom limits, checksum verification, or cancellation, use
/// [`PngDecoderConfig::decode_request`].
pub fn decode(data: &[u8]) -> crate::error::Result<PngDecodeOutput> {
    PngDecoderConfig::default().decode_request().decode(data)
}

/// Decode a PNG to packed, straight-alpha sRGB RGBA8 pixels using default safe limits.
pub fn decode_rgba8(data: &[u8]) -> crate::error::Result<PixelBuf> {
    PngDecoderConfig::default()
        .decode_request()
        .decode_rgba8(data)
}

/// Decode an APNG with full compositing using default safe limits (120 MP / 4 GiB).
pub fn decode_apng(data: &[u8]) -> crate::error::Result<ApngDecodeOutput> {
    PngDecoderConfig::default()
        .decode_request()
        .decode_apng(data)
}

/// Internal decode helper taking explicit config and pulse.
pub(crate) fn decode_with(
    data: &[u8],
    config: &PngDecoderConfig,
    pulse: Option<&dyn Pulse>,
) -> crate::error::Result<PngDecodeOutput> {
    let mut output =
        crate::decoder::decode_png_with_pulse(data, config, pulse.unwrap_or(&how_far::NoPulse))?;
    let icc = output
        .info
        .icc_profile
        .as_deref()
        .map(alloc::sync::Arc::from);
    output.pixels = crate::codec::tag_decoded_pixels(output.pixels, &output.info, icc)?;
    Ok(output)
}

// ── APNG decode ──────────────────────────────────────────────────────

/// Per-frame APNG timing metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ApngFrameInfo {
    /// Numerator of the frame delay fraction.
    pub delay_num: u16,
    /// Denominator of the frame delay fraction.
    /// Per the APNG spec, 0 is treated as 100 (i.e., delay_num/100 seconds).
    pub delay_den: u16,
}

/// A single composed APNG frame (canvas-sized pixels).
#[derive(Debug)]
#[non_exhaustive]
pub struct ApngFrame {
    /// Fully composited pixel data at the canvas dimensions.
    pub pixels: PixelBuf,
    /// Frame timing metadata.
    pub frame_info: ApngFrameInfo,
}

/// APNG decode output containing fully composed frames.
#[derive(Debug)]
#[non_exhaustive]
pub struct ApngDecodeOutput {
    /// All composed frames, each at the canvas dimensions.
    pub frames: Vec<ApngFrame>,
    /// Image metadata (canvas dimensions, color info, etc.).
    pub info: PngInfo,
    /// Animation loop count. 0 means infinite looping.
    pub num_plays: u32,
    /// Non-fatal warnings detected during decoding.
    pub warnings: Vec<PngWarning>,
}

/// Internal APNG decode helper taking explicit config and pulse.
pub(crate) fn decode_apng_with(
    data: &[u8],
    config: &PngDecoderConfig,
    pulse: Option<&dyn Pulse>,
) -> crate::error::Result<ApngDecodeOutput> {
    let active = pulse.unwrap_or(&how_far::NoPulse);
    active.check().map_err(|e| at!(PngError::from(e)))?;
    // Check if this is actually an APNG (with the decode's own CRC policy,
    // so probing doesn't reject a file `decode` accepts).
    let probe_info = crate::decoder::probe_png_with(data, config.skip_critical_chunk_crc)?;
    if !probe_info.sequence.is_animation() {
        // Non-animated PNG: decode normally, wrap as single frame
        let output = decode_with(data, config, pulse)?;
        let frame = ApngFrame {
            pixels: output.pixels,
            frame_info: ApngFrameInfo {
                delay_num: 0,
                delay_den: 100,
            },
        };
        return Ok(ApngDecodeOutput {
            frames: vec![frame],
            info: output.info,
            num_plays: 0,
            warnings: output.warnings,
        });
    }

    let mut result = crate::decoder::apng::decode_apng_composed_with_pulse(data, config, active)?;

    let info = crate::decoder::build_png_info(&result.ihdr, &mut result.ancillary);

    let icc = info.icc_profile.as_deref().map(alloc::sync::Arc::from);
    let frames = result
        .frames
        .into_iter()
        .map(|mut frame| {
            frame.pixels = crate::codec::tag_decoded_pixels(frame.pixels, &info, icc.clone())?;
            Ok(frame)
        })
        .collect::<crate::error::Result<Vec<_>>>()?;
    Ok(ApngDecodeOutput {
        frames,
        info,
        num_plays: result.num_plays,
        warnings: result.warnings,
    })
}

// ── sRGB standard chromaticities ─────────────────────────────────────

/// Standard sRGB chromaticities (cHRM values × 100000).
const SRGB_CHRM: [i32; 8] = [
    31270, 32900, // white point
    64000, 33000, // red
    30000, 60000, // green
    15000, 6000, // blue
];

/// Detect color management metadata conflicts.
pub(crate) fn detect_color_warnings(
    srgb_intent: Option<u8>,
    gamma: Option<u32>,
    chrm: Option<&[i32; 8]>,
    cicp: Option<&[u8; 4]>,
    icc_profile: Option<&[u8]>,
) -> Vec<PngWarning> {
    let mut warnings = Vec::new();
    let has_srgb = srgb_intent.is_some();
    let has_cicp = cicp.is_some();
    let has_iccp = icc_profile.is_some();

    if has_srgb && has_cicp {
        warnings.push(PngWarning::SrgbCicpConflict);
    }
    if has_iccp && has_srgb {
        warnings.push(PngWarning::IccpSrgbConflict);
    }
    if has_cicp && has_iccp {
        warnings.push(PngWarning::CicpIccpConflict);
    }
    if has_cicp && chrm.is_some() {
        warnings.push(PngWarning::CicpChrmConflict);
    }
    if has_srgb {
        if let Some(g) = gamma
            && g != 45455
        {
            warnings.push(PngWarning::SrgbGamaMismatch { actual_gamma: g });
        }
        if let Some(c) = chrm
            && c != &SRGB_CHRM
        {
            warnings.push(PngWarning::SrgbChrmMismatch);
        }
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a minimal PNG with a custom IHDR (valid signature + IHDR + IEND, no IDAT).
    /// The image will fail to decode fully but will hit limits checks first.
    fn craft_ihdr_png(width: u32, height: u32, color_type: u8, bit_depth: u8) -> Vec<u8> {
        let mut buf = Vec::new();
        // PNG signature
        buf.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
        // IHDR chunk: length=13
        buf.extend_from_slice(&13u32.to_be_bytes());
        let ihdr_type = b"IHDR";
        buf.extend_from_slice(ihdr_type);
        buf.extend_from_slice(&width.to_be_bytes());
        buf.extend_from_slice(&height.to_be_bytes());
        buf.push(bit_depth);
        buf.push(color_type);
        buf.push(0); // compression
        buf.push(0); // filter
        buf.push(0); // interlace
        let crc = zenflate::crc32(zenflate::crc32(0, ihdr_type), &buf[16..29]);
        buf.extend_from_slice(&crc.to_be_bytes());
        // Empty IDAT (needed to get past chunk parsing to limits check)
        let idat_data: &[u8] = &[];
        buf.extend_from_slice(&0u32.to_be_bytes());
        let idat_type = b"IDAT";
        buf.extend_from_slice(idat_type);
        let crc = zenflate::crc32(zenflate::crc32(0, idat_type), idat_data);
        buf.extend_from_slice(&crc.to_be_bytes());
        // IEND
        buf.extend_from_slice(&0u32.to_be_bytes());
        let iend_type = b"IEND";
        buf.extend_from_slice(iend_type);
        let crc = zenflate::crc32(0, iend_type);
        buf.extend_from_slice(&crc.to_be_bytes());
        buf
    }

    #[test]
    fn limits_default_rejects_oversized() {
        let png = craft_ihdr_png(65535, 65535, 6, 8);
        let result = decode(&png);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            matches!(err.error(), PngError::LimitExceeded(_)),
            "expected Limit, got: {err:?}"
        );
    }

    #[test]
    fn limits_unlimited_skips_checks() {
        let png = craft_ihdr_png(65535, 65535, 6, 8);
        let result = PngDecoderConfig::unlimited().decode_request().decode(&png);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            !matches!(err.error(), PngError::LimitExceeded(_)),
            "expected non-limits error, got: {err:?}"
        );
    }

    #[test]
    fn limits_custom_pixel_threshold() {
        let png = craft_ihdr_png(100, 100, 6, 8);
        let config = PngDecoderConfig::unlimited().with_max_pixels(5_000);
        let result = config.decode_request().decode(&png);
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err().error(),
            PngError::LimitExceeded(_)
        ));
    }

    #[test]
    fn limits_custom_memory_threshold() {
        let png = craft_ihdr_png(100, 100, 6, 8);
        let config = PngDecoderConfig::unlimited().with_max_memory(20_000);
        let result = config.decode_request().decode(&png);
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err().error(),
            PngError::LimitExceeded(_)
        ));
    }

    #[test]
    fn default_skips_checksums() {
        let config = PngDecoderConfig::default();
        assert_eq!(config.max_pixels(), Some(120_000_000));
        assert_eq!(config.max_memory_bytes(), Some(4 * 1024 * 1024 * 1024));
        assert!(config.skip_decompression_checksum());
        assert!(config.skip_critical_chunk_crc());
        assert!(!config.verify_checksums());
    }

    #[test]
    fn unlimited_has_no_limits_and_skips_checksums() {
        let config = PngDecoderConfig::unlimited();
        assert!(config.max_pixels().is_none());
        assert!(config.max_memory_bytes().is_none());
        assert!(config.skip_decompression_checksum());
        assert!(config.skip_critical_chunk_crc());
    }

    #[test]
    fn strict_verifies_checksums_and_keeps_safe_limits() {
        let config = PngDecoderConfig::strict();
        assert_eq!(
            config.max_pixels(),
            Some(PngDecoderConfig::DEFAULT_MAX_PIXELS)
        );
        assert_eq!(
            config.max_memory_bytes(),
            Some(PngDecoderConfig::DEFAULT_MAX_MEMORY)
        );
        assert!(!config.skip_decompression_checksum());
        assert!(!config.skip_critical_chunk_crc());
        assert!(config.verify_checksums());
    }

    #[test]
    fn detect_srgb_cicp_conflict() {
        let w = detect_color_warnings(Some(0), None, None, Some(&[1, 13, 0, 1]), None);
        assert!(w.contains(&PngWarning::SrgbCicpConflict));
    }

    #[test]
    fn detect_iccp_srgb_conflict() {
        let w = detect_color_warnings(Some(0), None, None, None, Some(&[0]));
        assert!(w.contains(&PngWarning::IccpSrgbConflict));
    }

    #[test]
    fn detect_srgb_gama_mismatch() {
        let w = detect_color_warnings(Some(0), Some(50000), None, None, None);
        assert!(w.contains(&PngWarning::SrgbGamaMismatch {
            actual_gamma: 50000
        }));
    }

    #[test]
    fn detect_srgb_gama_correct() {
        let w = detect_color_warnings(Some(0), Some(45455), None, None, None);
        assert!(
            !w.iter()
                .any(|w| matches!(w, PngWarning::SrgbGamaMismatch { .. }))
        );
    }

    #[test]
    fn detect_srgb_chrm_mismatch() {
        let bad_chrm: [i32; 8] = [31270, 32900, 64000, 33000, 30000, 60000, 15000, 7000];
        let w = detect_color_warnings(Some(0), None, Some(&bad_chrm), None, None);
        assert!(w.contains(&PngWarning::SrgbChrmMismatch));
    }

    #[test]
    fn detect_srgb_chrm_correct() {
        let w = detect_color_warnings(Some(0), None, Some(&SRGB_CHRM), None, None);
        assert!(!w.contains(&PngWarning::SrgbChrmMismatch));
    }

    #[test]
    fn no_warnings_when_clean() {
        let w = detect_color_warnings(Some(0), Some(45455), Some(&SRGB_CHRM), None, None);
        assert!(w.is_empty());
    }

    #[test]
    fn with_skip_decompression_checksum_builder() {
        let config = PngDecoderConfig::strict().with_skip_decompression_checksum(true);
        assert!(config.skip_decompression_checksum());
        let config2 = PngDecoderConfig::unlimited().with_skip_decompression_checksum(false);
        assert!(!config2.skip_decompression_checksum());
    }

    #[test]
    fn with_skip_critical_chunk_crc_builder() {
        let config = PngDecoderConfig::strict().with_skip_critical_chunk_crc(true);
        assert!(config.skip_critical_chunk_crc());
        let config2 = PngDecoderConfig::unlimited().with_skip_critical_chunk_crc(false);
        assert!(!config2.skip_critical_chunk_crc());
    }

    // ── Ancillary chunk integration tests via probe() ──────────────

    /// Helper: build a PNG with IHDR + arbitrary ancillary chunks + IDAT + IEND.
    fn craft_png_with_chunks(
        width: u32,
        height: u32,
        color_type: u8,
        bit_depth: u8,
        chunks: &[(&[u8; 4], &[u8])],
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        // PNG signature
        buf.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
        // IHDR
        let ihdr_start = buf.len();
        buf.extend_from_slice(&13u32.to_be_bytes());
        buf.extend_from_slice(b"IHDR");
        buf.extend_from_slice(&width.to_be_bytes());
        buf.extend_from_slice(&height.to_be_bytes());
        buf.push(bit_depth);
        buf.push(color_type);
        buf.push(0);
        buf.push(0);
        buf.push(0); // compression, filter, interlace
        let crc = zenflate::crc32(
            zenflate::crc32(0, b"IHDR"),
            &buf[ihdr_start + 8..ihdr_start + 8 + 13],
        );
        buf.extend_from_slice(&crc.to_be_bytes());
        // Ancillary chunks
        for &(ctype, cdata) in chunks {
            buf.extend_from_slice(&(cdata.len() as u32).to_be_bytes());
            buf.extend_from_slice(ctype);
            buf.extend_from_slice(cdata);
            let crc = zenflate::crc32(zenflate::crc32(0, ctype), cdata);
            buf.extend_from_slice(&crc.to_be_bytes());
        }
        // Empty IDAT
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(b"IDAT");
        let crc = zenflate::crc32(zenflate::crc32(0, b"IDAT"), &[]);
        buf.extend_from_slice(&crc.to_be_bytes());
        // IEND
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(b"IEND");
        let crc = zenflate::crc32(0, b"IEND");
        buf.extend_from_slice(&crc.to_be_bytes());
        buf
    }

    #[test]
    fn probe_phys_meter() {
        let mut phys_data = [0u8; 9];
        phys_data[0..4].copy_from_slice(&3780u32.to_be_bytes());
        phys_data[4..8].copy_from_slice(&3780u32.to_be_bytes());
        phys_data[8] = 1;
        let png = craft_png_with_chunks(4, 4, 2, 8, &[(b"pHYs", &phys_data)]);
        let info = probe(&png).unwrap();
        assert_eq!(info.pixels_per_unit_x, Some(3780));
        assert_eq!(info.pixels_per_unit_y, Some(3780));
        assert_eq!(info.phys_unit, Some(PhysUnit::Meter));
    }

    #[test]
    fn probe_phys_unknown() {
        let mut phys_data = [0u8; 9];
        phys_data[0..4].copy_from_slice(&1u32.to_be_bytes());
        phys_data[4..8].copy_from_slice(&2u32.to_be_bytes());
        phys_data[8] = 0;
        let png = craft_png_with_chunks(4, 4, 2, 8, &[(b"pHYs", &phys_data)]);
        let info = probe(&png).unwrap();
        assert_eq!(info.pixels_per_unit_x, Some(1));
        assert_eq!(info.pixels_per_unit_y, Some(2));
        assert_eq!(info.phys_unit, Some(PhysUnit::Unknown));
    }

    #[test]
    fn probe_text_chunks() {
        let mut text1 = Vec::new();
        text1.extend_from_slice(b"Author");
        text1.push(0);
        text1.extend_from_slice(b"Alice");
        let mut text2 = Vec::new();
        text2.extend_from_slice(b"Comment");
        text2.push(0);
        text2.extend_from_slice(b"test");
        let png = craft_png_with_chunks(4, 4, 2, 8, &[(b"tEXt", &text1), (b"tEXt", &text2)]);
        let info = probe(&png).unwrap();
        assert_eq!(info.text_chunks.len(), 2);
        assert_eq!(info.text_chunks[0].keyword, "Author");
        assert_eq!(info.text_chunks[0].text, "Alice");
        assert!(!info.text_chunks[0].compressed);
        assert_eq!(info.text_chunks[1].keyword, "Comment");
        assert_eq!(info.text_chunks[1].text, "test");
    }

    #[test]
    fn probe_bkgd_rgb() {
        let mut bkgd = [0u8; 6];
        bkgd[0..2].copy_from_slice(&255u16.to_be_bytes());
        bkgd[2..4].copy_from_slice(&128u16.to_be_bytes());
        bkgd[4..6].copy_from_slice(&0u16.to_be_bytes());
        let png = craft_png_with_chunks(4, 4, 2, 8, &[(b"bKGD", &bkgd)]);
        let info = probe(&png).unwrap();
        assert_eq!(info.background, Some(PngBackground::Rgb(255, 128, 0)));
    }

    #[test]
    fn probe_bkgd_gray() {
        let bkgd = 42u16.to_be_bytes();
        let png = craft_png_with_chunks(4, 4, 0, 8, &[(b"bKGD", &bkgd)]);
        let info = probe(&png).unwrap();
        assert_eq!(info.background, Some(PngBackground::Gray(42)));
    }

    #[test]
    fn probe_time() {
        let mut time_data = [0u8; 7];
        time_data[0..2].copy_from_slice(&2026u16.to_be_bytes());
        time_data[2] = 3;
        time_data[3] = 18;
        time_data[4] = 14;
        time_data[5] = 30;
        time_data[6] = 45;
        let png = craft_png_with_chunks(4, 4, 2, 8, &[(b"tIME", &time_data)]);
        let info = probe(&png).unwrap();
        let t = info.last_modified.unwrap();
        assert_eq!(t.year, 2026);
        assert_eq!(t.month, 3);
        assert_eq!(t.day, 18);
        assert_eq!(t.hour, 14);
        assert_eq!(t.minute, 30);
        assert_eq!(t.second, 45);
    }

    #[test]
    fn probe_sbit_rgb() {
        let png = craft_png_with_chunks(4, 4, 2, 8, &[(b"sBIT", &[5, 6, 5])]);
        let info = probe(&png).unwrap();
        assert_eq!(info.significant_bits, Some(SignificantBits::Rgb(5, 6, 5)));
    }

    #[test]
    fn probe_sbit_rgba() {
        let png = craft_png_with_chunks(4, 4, 6, 8, &[(b"sBIT", &[5, 6, 5, 8])]);
        let info = probe(&png).unwrap();
        assert_eq!(
            info.significant_bits,
            Some(SignificantBits::Rgba(5, 6, 5, 8))
        );
    }

    #[test]
    fn probe_no_ancillary_defaults() {
        let png = craft_png_with_chunks(4, 4, 2, 8, &[]);
        let info = probe(&png).unwrap();
        assert!(info.pixels_per_unit_x.is_none());
        assert!(info.pixels_per_unit_y.is_none());
        assert!(info.phys_unit.is_none());
        assert!(info.text_chunks.is_empty());
        assert!(info.background.is_none());
        assert!(info.last_modified.is_none());
        assert!(info.significant_bits.is_none());
    }

    // ── Encode→decode roundtrip tests for new ancillary chunks ──

    #[test]
    fn roundtrip_phys_text_time() {
        use imgref::ImgVec;
        use rgb::Rgb;

        let pixels = ImgVec::new(
            vec![
                Rgb {
                    r: 128u8,
                    g: 64,
                    b: 32
                };
                16
            ],
            4,
            4,
        );
        let png_meta = crate::PngMetadata::new()
            .with_phys(3780, 3780, PhysUnit::Meter)
            .with_text("Author", "zenpng test")
            .with_text("Comment", "roundtrip")
            .with_last_modified(PngTime {
                year: 2026,
                month: 3,
                day: 18,
                hour: 15,
                minute: 0,
                second: 0,
            });
        let config = crate::PngEncoderConfig::default();
        let encoded = config
            .encode_request()
            .with_png_metadata(&png_meta)
            .encode(
                zenpixels::PixelView::from_imgref(pixels.as_ref(), zenpixels::ColorSpace::SRGB)
                    .unwrap(),
            )
            .unwrap();

        let info = probe(encoded.data()).unwrap();
        assert_eq!(info.pixels_per_unit_x, Some(3780));
        assert_eq!(info.pixels_per_unit_y, Some(3780));
        assert_eq!(info.phys_unit, Some(PhysUnit::Meter));
        assert_eq!(info.text_chunks.len(), 2);
        assert_eq!(info.text_chunks[0].keyword, "Author");
        assert_eq!(info.text_chunks[0].text, "zenpng test");
        assert_eq!(info.text_chunks[1].keyword, "Comment");
        assert_eq!(info.text_chunks[1].text, "roundtrip");
        let t = info.last_modified.unwrap();
        assert_eq!(t.year, 2026);
        assert_eq!(t.month, 3);
        assert_eq!(t.day, 18);
        assert_eq!(t.hour, 15);
        assert_eq!(t.minute, 0);
        assert_eq!(t.second, 0);
    }

    #[test]
    fn roundtrip_phys_unknown_unit() {
        use imgref::ImgVec;
        use rgb::Rgb;

        let pixels = ImgVec::new(vec![Rgb { r: 0u8, g: 0, b: 0 }; 4], 2, 2);
        let png_meta = crate::PngMetadata::new().with_phys(1, 2, PhysUnit::Unknown);
        let encoded = crate::PngEncoderConfig::default()
            .encode_request()
            .with_png_metadata(&png_meta)
            .encode(
                zenpixels::PixelView::from_imgref(pixels.as_ref(), zenpixels::ColorSpace::SRGB)
                    .unwrap(),
            )
            .unwrap();

        let info = probe(encoded.data()).unwrap();
        assert_eq!(info.pixels_per_unit_x, Some(1));
        assert_eq!(info.pixels_per_unit_y, Some(2));
        assert_eq!(info.phys_unit, Some(PhysUnit::Unknown));
    }
}
