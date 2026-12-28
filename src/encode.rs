//! PNG encoding.

use alloc::borrow::Cow;
use alloc::vec::Vec;
#[cfg(test)]
use rgb::{Gray, Rgb, Rgba};
use zenpixels::{PixelFormat, PixelView, SampleLayout};

use zencodec::Metadata;

use enough::Stop;

use crate::encoder::PngWriteMetadata;
use crate::encoder::metadata::PngMetadata;
use crate::indexed::IndexedImage;
use whereat::at;

use crate::error::PngError;
use crate::types::{Compression, EncodedPng};

// Clones share one soft cutoff across all strips and animation frames.
#[derive(Clone)]
pub(crate) struct CompressionDeadline(alloc::sync::Arc<dyn Stop + core::panic::RefUnwindSafe>);

impl core::fmt::Debug for CompressionDeadline {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("CompressionDeadline")
    }
}

/// Unified PNG encoder configuration.
///
/// Controls compression level, parallelism, lossless downcasts, near-lossless
/// rounding, `iDOT` segmentation, and optional default [`PngMetadata`].
/// Implements [`zencodec::encode::EncoderConfig`] and starts per-call native
/// encodes via [`encode_request`](Self::encode_request).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct PngEncoderConfig {
    pub(crate) compression_deadline: Option<CompressionDeadline>,
    /// PNG compression level.
    pub(crate) compression: Compression,
    /// Use threads where they pay off. Default: true.
    pub(crate) parallel: bool,
    /// Keep RGB sample codes under zero alpha.
    pub(crate) preserve_transparent_rgb: bool,
    /// Near-lossless: number of least-significant bits to round (0-4).
    pub(crate) near_lossless_bits: u8,
    /// Maximum number of threads for compression (`0` = automatic, `1` = sequential).
    pub(crate) max_threads: usize,
    /// Number of `iDOT` decode segments (`0` or `1` = disabled, `2..=16` = enabled).
    pub(crate) decode_segments: u32,
    /// Lossless color-type and bit-depth downcast options.
    pub(crate) downcast: DowncastFlags,
    /// Minimum effort floor time budget in milliseconds (`0` = disabled).
    pub(crate) min_effort_time_budget_ms: u32,
    /// Optional pixel threshold for buffering small images at effort 0 so
    /// lossless downcasts run (`0` = keep effort 0 streaming).
    pub(crate) small_image_buffer_pixels: u64,
    /// Optional PNG-specific ancillary metadata chunks.
    pub(crate) png_metadata: PngMetadata,
    /// Shared zencodec operating-point resolution state.
    pub(crate) operating: crate::codec::OperatingParams,
    /// Generic effort override (zencodec).
    pub(crate) effort: Option<i32>,
    /// Generic quality override (zencodec).
    pub(crate) quality: Option<f32>,
    /// Lossless mode flag (zencodec; true by default).
    pub(crate) lossless: bool,
    /// Streaming preference from `EncoderConfig::with_prefer_streaming`.
    pub(crate) prefer_streaming: Option<bool>,
    /// Whether `with_downcast` was called explicitly (streaming preference leaves it alone).
    pub(crate) downcast_set: bool,
}

/// Short alias for [`PngEncoderConfig`].
pub type EncoderConfig = PngEncoderConfig;

/// Default small-image pixel threshold (256×256) below which effort 1 buffers
/// raw rows instead of pre-filtered rows so lossless downcasts run at zero
/// extra memory cost (`PreFilteredState` already retains every filtered row).
pub(crate) const DEFAULT_SMALL_IMAGE_E1_BUFFER_PIXELS: u64 = 256 * 256;

impl Default for PngEncoderConfig {
    fn default() -> Self {
        Self::new()
    }
}

/// Lossless downcast knobs applied before filtering.
///
/// These predicates run once over the input. Most early-exit on the first
/// disqualifying pixel — on photographic content they bail in row 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct DowncastFlags {
    /// Detect all-opaque RGBA and emit RGB (drops the alpha channel).
    /// Saves 25% of raw pixel bytes before filtering.
    pub rgba_to_rgb: bool,
    /// Detect `R == G == B` for every pixel and emit Grayscale (or
    /// GrayscaleAlpha when alpha is needed). Saves 50–67% of raw bytes.
    pub rgb_to_gray: bool,
    /// Detect every grayscale value being a multiple of 17 / 85 / 255 and
    /// emit 4-/2-/1-bit grayscale via sub-byte packing. Up to 8× reduction
    /// on line art and B&W scans.
    pub sub_byte_gray: bool,
    /// Detect ≤256 unique colors and emit indexed PNG with PLTE/tRNS.
    pub indexed: bool,
    /// Detect binary alpha + a single exclusive transparent color and emit
    /// it via tRNS instead of a full alpha channel.
    pub alpha_to_trns: bool,
    /// Detect 16-bit channels with PNG-lossless bit-replication
    /// (`hi == lo` per pair → `u16 = u8 * 0x0101`) and downcast to 8-bit.
    /// This is the correct PNG-lossless 16→8 condition; use this on inputs
    /// produced by widening 8-bit data via bit-replication.
    pub downcast_16_to_8_replicated: bool,
    /// Detect 16-bit channels whose low byte is always zero and downcast
    /// by dropping the low byte. This is **not** a strict round-trip under
    /// PNG semantics: a decoder reconstructs `0x12 → 0x1212`, not `0x1200`,
    /// so the encoded color drifts. Off by default; enable only when the
    /// caller's pipeline treats u16 channels as `u8 << 8`.
    pub downcast_16_to_8_low_zero: bool,
    /// Detect Display-P3 / Rec.2020 / Adobe-RGB inputs whose pixels all
    /// fall within sRGB primaries, transform values into sRGB, and re-tag.
    /// More expensive than the byte-level predicates (per-pixel matrix
    /// multiply with early-exit) — gated on `compression.effort() >= 7`.
    /// Off by default until the implementation lands.
    pub gamut_downcast: bool,
}

impl Default for DowncastFlags {
    fn default() -> Self {
        Self {
            rgba_to_rgb: true,
            rgb_to_gray: true,
            sub_byte_gray: true,
            indexed: true,
            alpha_to_trns: true,
            downcast_16_to_8_replicated: true,
            downcast_16_to_8_low_zero: false,
            gamut_downcast: false,
        }
    }
}

impl DowncastFlags {
    /// Disable every downcast — write the input format verbatim.
    #[must_use]
    pub fn none() -> Self {
        Self {
            rgba_to_rgb: false,
            rgb_to_gray: false,
            sub_byte_gray: false,
            indexed: false,
            alpha_to_trns: false,
            downcast_16_to_8_replicated: false,
            downcast_16_to_8_low_zero: false,
            gamut_downcast: false,
        }
    }
}

impl PngEncoderConfig {
    /// Create a default PNG encoder config (balanced lossless compression, parallel enabled).
    #[must_use]
    pub fn new() -> Self {
        Self {
            compression_deadline: None,
            compression: Compression::default(),
            parallel: true,
            preserve_transparent_rgb: false,
            near_lossless_bits: 0,
            max_threads: 0,
            decode_segments: 0,
            downcast: DowncastFlags::default(),
            min_effort_time_budget_ms: 0,
            small_image_buffer_pixels: 0,
            png_metadata: PngMetadata::default(),
            operating: crate::codec::OperatingParams::default(),
            effort: None,
            quality: None,
            lossless: true,
            prefer_streaming: None,
            downcast_set: false,
        }
    }

    /// Stop searching for smaller output once this signal fires. The encoder
    /// can still finish a valid file. To abort the operation, use its pulse.
    /// Clones of this configuration share the same deadline.
    #[must_use]
    pub fn with_compression_deadline(
        mut self,
        deadline: impl Stop + core::panic::RefUnwindSafe + 'static,
    ) -> Self {
        self.compression_deadline = Some(CompressionDeadline(alloc::sync::Arc::new(deadline)));
        self
    }

    pub(crate) fn compression_deadline(&self) -> &dyn Stop {
        match &self.compression_deadline {
            Some(d) => d.0.as_ref(),
            None => &how_far::NoPulse,
        }
    }

    /// Set compression level.
    #[must_use]
    pub fn with_compression(mut self, compression: Compression) -> Self {
        self.compression = compression;
        self.operating.set_native_compression();
        self
    }

    /// Configured compression level.
    #[inline]
    #[must_use]
    pub const fn compression(&self) -> Compression {
        self.compression
    }

    /// Allow threads where they pay off (the default), or `false` for a
    /// single-threaded encode. Same output either way.
    #[must_use]
    pub const fn with_parallel(mut self, parallel: bool) -> Self {
        self.parallel = parallel;
        self
    }

    /// Whether parallel encoding is enabled.
    #[inline]
    #[must_use]
    pub const fn parallel(&self) -> bool {
        self.parallel
    }

    /// Select sequential or automatic parallel encoding. The default is
    /// [`ThreadingPolicy::Parallel`](zencodec::ThreadingPolicy::Parallel).
    /// A sequential job limit takes precedence over this setting.
    #[must_use]
    pub fn with_threading(mut self, policy: zencodec::ThreadingPolicy) -> Self {
        self.parallel = policy.is_parallel();
        self
    }

    /// Cap native encoder workers. `0` (the default) uses available cores;
    /// `1` forces sequential encoding regardless of the threading policy.
    #[must_use]
    pub const fn with_max_threads(mut self, max_threads: usize) -> Self {
        self.max_threads = max_threads;
        self
    }

    /// Configured thread cap (`0` = automatic, `1` = sequential, `N > 1` = cap).
    #[inline]
    #[must_use]
    pub const fn max_threads(&self) -> usize {
        self.max_threads
    }

    /// Preserve RGB under zero alpha in still, row and truecolor APNG output.
    /// Exact APNG uses byte-based SOURCE delta rectangles instead of the
    /// blend/disposal search, whose choices are based on visible pixels.
    #[must_use]
    pub fn with_preserve_transparent_rgb(mut self, preserve: bool) -> Self {
        self.preserve_transparent_rgb = preserve;
        self.operating.preserve_pinned = true;
        self
    }

    /// Whether RGB values under zero alpha are preserved verbatim.
    #[inline]
    #[must_use]
    pub const fn preserve_transparent_rgb(&self) -> bool {
        self.preserve_transparent_rgb
    }

    /// Set near-lossless bit rounding (0-4).
    #[must_use]
    pub const fn with_near_lossless_bits(mut self, bits: u8) -> Self {
        self.near_lossless_bits = bits;
        self
    }

    /// Configured near-lossless bit rounding (`0` = lossless).
    #[inline]
    #[must_use]
    pub const fn near_lossless_bits(&self) -> u8 {
        self.near_lossless_bits
    }

    /// Split the image data into `segments` independently decodable strips
    /// with an `iDOT` table (`0` or `1` disables `iDOT`; `2..=16` enables it).
    #[must_use]
    pub const fn with_decode_segments(mut self, segments: u32) -> Self {
        self.decode_segments = segments;
        self
    }

    /// Configured `iDOT` decode segment count (`0` or `1` = disabled).
    #[inline]
    #[must_use]
    pub const fn decode_segments(&self) -> u32 {
        self.decode_segments
    }

    /// Replace the downcast flag set wholesale.
    #[must_use]
    pub const fn with_downcast(mut self, flags: DowncastFlags) -> Self {
        self.downcast = flags;
        self.downcast_set = true;
        self
    }

    /// Configured lossless downcast flags.
    #[inline]
    #[must_use]
    pub const fn downcast(&self) -> DowncastFlags {
        self.downcast
    }

    /// Attach default PNG-specific ancillary metadata to this config.
    ///
    /// For per-image metadata without cloning the config, prefer
    /// [`EncodeRequest::with_png_metadata`] or [`crate::PngEncodeJob::with_png_metadata`].
    #[must_use]
    pub fn with_png_metadata(mut self, metadata: PngMetadata) -> Self {
        self.png_metadata = metadata;
        self
    }

    /// Default PNG-specific ancillary metadata attached to this config.
    #[inline]
    #[must_use]
    pub fn png_metadata(&self) -> &PngMetadata {
        &self.png_metadata
    }

    /// Set the generic lossy quality target (`0.0..=100.0`).
    ///
    /// Values `< 100.0` implicitly disable lossless mode (enabling auto-indexed
    /// lossy encoding when a quantizer feature is enabled).
    #[must_use]
    pub fn with_generic_quality(mut self, quality: f32) -> Self {
        self.operating.clear_fidelity();
        self.quality = Some(quality);
        if quality < 100.0 {
            self.lossless = false;
        }
        self
    }

    /// Configured generic lossy quality target, if set.
    #[inline]
    #[must_use]
    pub fn generic_quality(&self) -> Option<f32> {
        self.quality
    }

    /// Enable or disable lossless mode.
    #[must_use]
    pub fn with_lossless(mut self, lossless: bool) -> Self {
        self.operating.clear_fidelity();
        self.lossless = lossless;
        self
    }

    /// Whether lossless mode is enabled.
    #[inline]
    #[must_use]
    pub fn is_lossless(&self) -> Option<bool> {
        Some(self.lossless)
    }

    /// Start a per-call [`EncodeRequest`] borrowing this configuration.
    #[inline]
    #[must_use]
    pub const fn encode_request(&self) -> EncodeRequest<'_> {
        EncodeRequest::new(self)
    }

    /// Set a portable small-image effort floor by time budget (in milliseconds).
    ///
    /// When non-zero, small images whose predicted p90 encode time fits inside
    /// `budget_ms` are automatically raised to a higher effort (up to effort 19)
    /// for smaller files. Never lowers the caller's configured [`compression`](Self::compression)
    /// effort. Default: `0` (disabled).
    #[must_use]
    pub const fn with_min_effort_time_budget_ms(mut self, budget_ms: u32) -> Self {
        self.min_effort_time_budget_ms = budget_ms;
        self
    }

    /// Configured small-image effort-floor time budget in milliseconds (`0` = disabled).
    #[must_use]
    pub const fn min_effort_time_budget_ms(&self) -> u32 {
        self.min_effort_time_budget_ms
    }

    /// Buffer small row-push images up to `max_pixels` at effort 0 (and raise the
    /// effort 1 threshold above its 256×256 default) so lossless downcasts run
    /// (`RGBA -> RGB`, `RGB -> Gray`, indexed, `alpha -> tRNS`, `16 -> 8`).
    ///
    /// When `max_pixels == 0` (the default), effort 0 remains true streaming
    /// (`OutputTiming::streaming(0)`) while effort 1 still buffers images up to
    /// 256×256 pixels whenever downcasts are enabled (costing zero extra memory
    /// vs pre-filtered buffering).
    #[must_use]
    pub const fn with_small_image_buffer_pixels(mut self, max_pixels: u64) -> Self {
        self.small_image_buffer_pixels = max_pixels;
        self
    }

    /// Configured pixel threshold for small-image effort-0 row buffering (`0` = disabled).
    #[must_use]
    pub const fn small_image_buffer_pixels(&self) -> u64 {
        self.small_image_buffer_pixels
    }

    /// Compute the effective effort for an image of `width × height` with
    /// `channels` color/alpha channels, honoring [`min_effort_time_budget_ms`](Self::min_effort_time_budget_ms).
    ///
    /// Uses a portable integer fixed-cost + per-byte model calibrated on small
    /// images (24²–512²) so output is deterministic across hosts and never
    /// lowers the caller's configured effort.
    pub(crate) fn effective_effort_for_image(
        &self,
        width: u32,
        height: u32,
        channels: usize,
    ) -> u32 {
        let requested = self.compression.effort();
        if self.min_effort_time_budget_ms == 0 || width == 0 || height == 0 {
            return requested;
        }
        let budget_us = u64::from(self.min_effort_time_budget_ms).saturating_mul(1_000);
        let bytes = u64::from(width)
            .saturating_mul(u64::from(height))
            .saturating_mul(channels.max(1) as u64);
        // (effort, fixed_overhead_us, ns_per_sample_byte) fitted to p90 small-image curves.
        const RUNGS: [(u32, u64, u64); 7] = [
            (19, 2_400, 750),
            (17, 1_100, 500),
            (15, 480, 270),
            (13, 380, 200),
            (7, 140, 52),
            (2, 60, 28),
            (1, 25, 9),
        ];
        for (effort, fixed_us, ns_per_byte) in RUNGS {
            if effort <= requested {
                break;
            }
            let est_us = fixed_us.saturating_add(bytes.saturating_mul(ns_per_byte) / 1_000);
            if est_us <= budget_us {
                return effort;
            }
        }
        requested
    }

    /// Build compression options from this config and caller-provided stops.
    pub(crate) fn compress_options<'a>(
        &self,
        cancel: &'a dyn Stop,
        deadline: &'a dyn Stop,
        remaining_ns: Option<&'a dyn Fn() -> Option<u64>>,
    ) -> crate::encoder::CompressOptions<'a> {
        crate::encoder::CompressOptions {
            preserve_transparent_rgb: self.preserve_transparent_rgb,
            parallel: self.parallel && self.max_threads != 1,
            cancel,
            deadline,
            remaining_ns,
            max_threads: self.max_threads,
            decode_segments: self.decode_segments,
        }
    }
}

/// PNG color type (internal, maps to PNG spec values).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // GrayscaleAlpha not yet used in encode, but kept for completeness
pub(crate) enum ColorType {
    Grayscale,
    Rgb,
    GrayscaleAlpha,
    Rgba,
}

impl ColorType {
    /// PNG spec color type byte.
    pub(crate) fn to_png_byte(self) -> u8 {
        match self {
            ColorType::Grayscale => 0,
            ColorType::Rgb => 2,
            ColorType::GrayscaleAlpha => 4,
            ColorType::Rgba => 6,
        }
    }

    /// Number of samples per pixel (color + alpha channels).
    pub(crate) fn channels(self) -> u8 {
        match self {
            ColorType::Grayscale => 1,
            ColorType::GrayscaleAlpha => 2,
            ColorType::Rgb => 3,
            ColorType::Rgba => 4,
        }
    }
}

/// PNG bit depth (internal).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BitDepth {
    Eight,
    Sixteen,
}

impl BitDepth {
    /// PNG spec bit depth value.
    pub(crate) fn to_png_byte(self) -> u8 {
        match self {
            BitDepth::Eight => 8,
            BitDepth::Sixteen => 16,
        }
    }
}

/// Resolve the same color carriers for still, palette and animation input.
/// The current format is authoritative. Source provenance may describe samples
/// before a conversion, so only reuse compatible wire declarations.
pub(crate) fn bind_view(
    img: &PixelView<'_>,
    config: &PngEncoderConfig,
    metadata: Option<&Metadata>,
) -> crate::error::Result<(PngEncoderConfig, Option<Metadata>)> {
    if img.width() == 0
        || img.height() == 0
        || img.width() > 0x7fff_ffff
        || img.height() > 0x7fff_ffff
    {
        return Err(at!(PngError::InvalidInput("invalid PNG dimensions".into())));
    }
    if img.format().layout().order().has_alpha_slot()
        && img.format().color().alpha() != zenpixels::AlphaMode::Straight
    {
        return Err(at!(PngError::InvalidInput(
            "native PNG encoding requires straight alpha".into()
        )));
    }
    let mut config = config.clone();
    let mut metadata = metadata.cloned();
    crate::codec::PngEncoder::bind_origin(img, &mut config, &mut metadata)?;
    crate::codec::PngEncoder::bind_png_color(img.format(), &mut config, &mut metadata)?;
    Ok((config, metadata))
}

pub(crate) fn packed_bytes<'a>(
    img: &PixelView<'a>,
    cancel: &dyn Stop,
) -> crate::error::Result<alloc::borrow::Cow<'a, [u8]>> {
    use alloc::borrow::Cow;
    cancel.check().map_err(|e| at!(PngError::from(e)))?;
    let swap = cfg!(target_endian = "little")
        && img.format().layout().sample() == zenpixels::SampleType::U16;
    if !swap && let Some(bytes) = img.as_contiguous_bytes() {
        return Ok(Cow::Borrowed(bytes));
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(img.tight_byte_len())
        .map_err(|e| at!(PngError::OutOfMemory(e.to_string())))?;
    for row in img.rows() {
        cancel.check().map_err(|e| at!(PngError::from(e)))?;
        if swap {
            for &[lo, hi] in row.as_chunks::<2>().0 {
                bytes.extend_from_slice(&[hi, lo]);
            }
        } else {
            bytes.extend_from_slice(row);
        }
    }
    Ok(Cow::Owned(bytes))
}

/// Per-call PNG encode request borrowing a [`PngEncoderConfig`], optional
/// codec-generic [`Metadata`], optional [`PngMetadata`], and optional [`Pulse`](how_far::Pulse).
#[derive(Clone, Copy)]
pub struct EncodeRequest<'a> {
    config: &'a PngEncoderConfig,
    metadata: Option<&'a Metadata>,
    png_metadata: Option<&'a PngMetadata>,
    pulse: Option<&'a dyn how_far::Pulse>,
}

impl<'a> EncodeRequest<'a> {
    /// Construct an encode request borrowing `config`.
    #[inline]
    #[must_use]
    pub const fn new(config: &'a PngEncoderConfig) -> Self {
        Self {
            config,
            metadata: None,
            png_metadata: None,
            pulse: None,
        }
    }

    /// Attach codec-generic metadata (`ICC`, `EXIF`, `XMP`, `CICP`, HDR).
    #[inline]
    #[must_use]
    pub const fn with_metadata(mut self, metadata: &'a Metadata) -> Self {
        self.metadata = Some(metadata);
        self
    }

    /// Attach PNG-specific ancillary metadata chunks (`gAMA`, `sRGB`, `cHRM`,
    /// `pHYs`, `tEXt`/`zTXt`/`iTXt`, `tIME`, unknown chunks, etc.).
    #[inline]
    #[must_use]
    pub const fn with_png_metadata(mut self, png_metadata: &'a PngMetadata) -> Self {
        self.png_metadata = Some(png_metadata);
        self
    }

    /// Attach a cooperative cancellation and progress pulse for this call.
    #[inline]
    #[must_use]
    pub const fn with_pulse(mut self, pulse: &'a dyn how_far::Pulse) -> Self {
        self.pulse = Some(pulse);
        self
    }

    fn effective_config(&self) -> Cow<'a, PngEncoderConfig> {
        match self.png_metadata {
            None => Cow::Borrowed(self.config),
            Some(extra) => {
                let mut cfg = self.config.clone();
                cfg.png_metadata = cfg.png_metadata.overlay(extra);
                Cow::Owned(cfg)
            }
        }
    }

    /// Encode native gray, gray-alpha, RGB, or RGBA samples of either PNG depth (8- or 16-bit).
    pub fn encode(self, img: PixelView<'_>) -> crate::error::Result<EncodedPng> {
        let cfg = self.effective_config();
        let bytes = encode_view_with(img, self.metadata, &cfg, self.pulse)?;
        Ok(EncodedPng::new(bytes, false))
    }

    /// Encode packed straight-alpha sRGB RGBA8 bytes directly without constructing a [`PixelView`].
    pub fn encode_rgba8(
        self,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> crate::error::Result<EncodedPng> {
        let view = PixelView::from_bytes(rgba, width, height, PixelFormat::RGBA8_SRGB)
            .map_err(crate::error::invalid_buffer)?;
        self.encode(view)
    }

    /// Encode packed sRGB RGB8 bytes directly without constructing a [`PixelView`].
    pub fn encode_rgb8(
        self,
        width: u32,
        height: u32,
        rgb: &[u8],
    ) -> crate::error::Result<EncodedPng> {
        let view = PixelView::from_bytes(rgb, width, height, PixelFormat::RGB8_SRGB)
            .map_err(crate::error::invalid_buffer)?;
        self.encode(view)
    }

    /// Encode a lossless pre-indexed PNG (`PLTE` + optional verbatim `tRNS` + raw indices).
    pub fn encode_indexed(self, image: &IndexedImage<'_>) -> crate::error::Result<EncodedPng> {
        let cfg = self.effective_config();
        crate::indexed::encode_preindexed(image, &cfg, self.metadata, self.pulse)
    }

    /// Encode a nonempty sequence of RGBA8 or native-endian RGBA16 canvases to APNG.
    pub fn encode_apng(
        self,
        frames: &[ApngFrameInput<'_>],
        num_plays: u32,
    ) -> crate::error::Result<EncodedPng> {
        let cfg = self.effective_config();
        let bytes = encode_apng_with(frames, num_plays, &cfg, self.metadata, self.pulse)?;
        Ok(EncodedPng::new(bytes, false))
    }

    /// Quantize straight RGBA8 pixels with `quantizer` and encode as indexed PNG.
    #[cfg(any(feature = "quantize", feature = "imagequant", feature = "__quantette"))]
    pub fn encode_quantized(
        self,
        img: PixelView<'_>,
        quantizer: &dyn crate::Quantizer,
    ) -> crate::error::Result<EncodedPng> {
        let cfg = self.effective_config();
        crate::indexed::encode_quantized_internal(img, &cfg, quantizer, self.metadata, self.pulse)
    }

    /// Auto-encode straight RGBA8 pixels: use indexed PNG when `gate` passes, else lossless truecolor.
    #[cfg(any(feature = "quantize", feature = "imagequant", feature = "__quantette"))]
    pub fn encode_auto(
        self,
        img: PixelView<'_>,
        quantizer: &dyn crate::Quantizer,
        gate: crate::QualityGate,
    ) -> crate::error::Result<EncodedPng> {
        let cfg = self.effective_config();
        crate::indexed::encode_auto_internal(img, &cfg, quantizer, gate, self.metadata, self.pulse)
    }

    /// Quantize APNG frames with a shared palette and encode as indexed APNG.
    #[cfg(any(feature = "quantize", feature = "imagequant", feature = "__quantette"))]
    pub fn encode_apng_quantized(
        self,
        frames: &[ApngFrameInput<'_>],
        num_plays: u32,
        quantizer: &dyn crate::Quantizer,
    ) -> crate::error::Result<EncodedPng> {
        let cfg = self.effective_config();
        crate::indexed::encode_apng_quantized_internal(
            frames,
            num_plays,
            &cfg,
            quantizer,
            self.metadata,
            self.pulse,
        )
    }

    /// Auto-encode APNG frames: indexed shared-palette APNG when `gate` passes, else truecolor APNG.
    #[cfg(any(feature = "quantize", feature = "imagequant", feature = "__quantette"))]
    pub fn encode_apng_auto(
        self,
        frames: &[ApngFrameInput<'_>],
        num_plays: u32,
        quantizer: &dyn crate::Quantizer,
        gate: crate::QualityGate,
    ) -> crate::error::Result<EncodedPng> {
        let cfg = self.effective_config();
        crate::indexed::encode_apng_auto_internal(
            frames,
            num_plays,
            &cfg,
            quantizer,
            gate,
            self.metadata,
            self.pulse,
        )
    }
}

/// Encode native gray, gray-alpha, RGB, or RGBA samples (8- or 16-bit) using default settings.
///
/// For custom compression, metadata, cancellation, or quantization, use
/// [`PngEncoderConfig::encode_request`].
pub fn encode(img: PixelView<'_>) -> crate::error::Result<EncodedPng> {
    PngEncoderConfig::default().encode_request().encode(img)
}

/// Encode packed straight-alpha sRGB RGBA8 bytes using default settings.
pub fn encode_rgba8(width: u32, height: u32, rgba: &[u8]) -> crate::error::Result<EncodedPng> {
    PngEncoderConfig::default()
        .encode_request()
        .encode_rgba8(width, height, rgba)
}

/// Encode packed sRGB RGB8 bytes using default settings.
pub fn encode_rgb8(width: u32, height: u32, rgb: &[u8]) -> crate::error::Result<EncodedPng> {
    PngEncoderConfig::default()
        .encode_request()
        .encode_rgb8(width, height, rgb)
}

/// Encode a lossless pre-indexed PNG (`PLTE` + optional verbatim `tRNS` + raw indices)
/// using default settings.
pub fn encode_indexed(image: &IndexedImage<'_>) -> crate::error::Result<EncodedPng> {
    PngEncoderConfig::default()
        .encode_request()
        .encode_indexed(image)
}

pub(crate) fn encode_view_with(
    img: PixelView<'_>,
    metadata: Option<&Metadata>,
    config: &PngEncoderConfig,
    pulse: Option<&dyn how_far::Pulse>,
) -> crate::error::Result<Vec<u8>> {
    let cancel = pulse.unwrap_or(&how_far::NoPulse);
    let layout = img.format().layout();
    let (color, depth) = crate::codec::pixel_format_to_png(layout)
        .filter(|_| {
            matches!(
                layout,
                SampleLayout::RGB8
                    | SampleLayout::RGBA8
                    | SampleLayout::GRAY8
                    | SampleLayout::GRAYA8
                    | SampleLayout::RGB16
                    | SampleLayout::RGBA16
                    | SampleLayout::GRAY16
                    | SampleLayout::GRAYA16
            )
        })
        .ok_or_else(|| {
            at!(PngError::InvalidBuffer(
                "expected native 8- or 16-bit gray, gray-alpha, RGB or RGBA".into()
            ))
        })?;
    let (config, metadata) = bind_view(&img, config, metadata)?;
    let bytes = packed_bytes(&img, cancel)?;
    encode_raw_with_pulse(
        &bytes,
        img.width(),
        img.height(),
        color,
        depth,
        metadata.as_ref(),
        &config,
        cancel,
        config.compression_deadline(),
    )
}

/// Chunk names the encoder writes itself. `unknown_chunks` entries naming
/// one of these are rejected so semantic metadata cannot be duplicated.
const EMITTED_CHUNK_TAGS: [[u8; 4]; 22] = [
    *b"IHDR", *b"PLTE", *b"IDAT", *b"IEND", *b"acTL", *b"fcTL", *b"fdAT", *b"tRNS", *b"gAMA",
    *b"cHRM", *b"sRGB", *b"iCCP", *b"cICP", *b"mDCV", *b"cLLI", *b"eXIf", *b"iTXt", *b"tEXt",
    *b"zTXt", *b"pHYs", *b"tIME", *b"iDOT",
];

/// Reject `unknown_chunks` entries that are not legal ancillary PNG chunk
/// names or name a chunk the encoder writes from semantic fields.
fn validate_unknown_chunks(
    chunks: &[crate::chunk::OwnedAncillaryChunk],
) -> crate::error::Result<()> {
    for c in chunks {
        let valid_name = c.tag[0].is_ascii_lowercase()
            && c.tag[2].is_ascii_uppercase()
            && c.tag.iter().all(u8::is_ascii_alphabetic);
        if !valid_name {
            return Err(at!(PngError::InvalidInput(alloc::format!(
                "unknown_chunks tag {:?} is not an ancillary PNG chunk name \
                 (lowercase first letter, ASCII letters, uppercase third letter)",
                core::str::from_utf8(&c.tag).unwrap_or("????")
            ))));
        }
        if EMITTED_CHUNK_TAGS.contains(&c.tag) {
            return Err(at!(PngError::InvalidInput(alloc::format!(
                "unknown_chunks tag {:?} is written from zenpng's semantic \
                 config fields; passing it would duplicate the chunk",
                core::str::from_utf8(&c.tag).unwrap_or("????")
            ))));
        }
    }
    Ok(())
}

/// The ancillary chunks a PNG gets from `metadata` and the config's
/// [`PngMetadata`] (shared by the one-shot encoder, pre-indexed encoder, APNG,
/// and every `push_rows` mode, so they write the same header).
pub(crate) fn png_write_meta<'a>(
    metadata: Option<&'a Metadata>,
    config: &'a PngEncoderConfig,
) -> crate::error::Result<PngWriteMetadata<'a>> {
    let pm = &config.png_metadata;
    validate_unknown_chunks(&pm.unknown_chunks)?;
    let mut write_meta = PngWriteMetadata::from_metadata(metadata);
    write_meta.source_gamma = pm.source_gamma;
    write_meta.srgb_intent = pm.srgb_intent;
    write_meta.chromaticities = pm.chromaticities;
    // Builder values override the Metadata-derived ones, but only when set —
    // `from_metadata` may already have populated these from `metadata`.
    write_meta.cicp = pm.cicp.or(write_meta.cicp);
    write_meta.content_light_level_raw = pm.content_light_level_raw;
    write_meta.mastering_display_raw = pm.mastering_display_raw;
    write_meta.content_light_level = pm.content_light_level.or(write_meta.content_light_level);
    write_meta.mastering_display = pm.mastering_display.or(write_meta.mastering_display);
    write_meta.pixels_per_unit_x = pm.pixels_per_unit_x;
    write_meta.pixels_per_unit_y = pm.pixels_per_unit_y;
    write_meta.phys_unit = pm.phys_unit;
    write_meta.text_chunks.clone_from(&pm.text_chunks);
    write_meta.last_modified = pm.last_modified;
    write_meta.unknown_chunks = &pm.unknown_chunks;
    Ok(write_meta)
}

/// An RGB ICC profile can't describe a greyscale PNG (iCCP must match the
/// colour type; readers reject or ignore the pair), so the grey reductions
/// are off when one will be written.
fn downcast_for_icc(dc: &DowncastFlags, meta: &PngWriteMetadata<'_>) -> DowncastFlags {
    let rgb_icc = meta
        .generic
        .and_then(|m| m.icc_profile.as_deref())
        .is_some_and(|icc| {
            zenpixels::IccColorSpace::from_icc(icc) == Some(zenpixels::IccColorSpace::Rgb)
        });
    let mut out = *dc;
    if rgb_icc {
        out.rgb_to_gray = false;
        out.sub_byte_gray = false;
    }
    out
}

/// Low-level encode: raw bytes to PNG with metadata and config applied.
///
/// Automatically optimizes color type and bit depth for smallest output:
/// - RGBA → RGB (strip opaque alpha), GrayscaleAlpha, or Grayscale
/// - RGB → Grayscale (when R==G==B)
/// - 16-bit → 8-bit (when all samples fit in 8 bits)
/// - Truecolor → Indexed (when ≤256 unique colors)
#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_raw_with_pulse(
    bytes: &[u8],
    width: u32,
    height: u32,
    color_type: ColorType,
    bit_depth: BitDepth,
    metadata: Option<&Metadata>,
    config: &PngEncoderConfig,
    pulse: &dyn how_far::Pulse,
    deadline: &dyn Stop,
) -> crate::error::Result<Vec<u8>> {
    use how_far::{Complete, PhaseSpec, ProgressExt, Stages, Total};

    pulse.check().map_err(|e| at!(PngError::from(e)))?;
    let effort =
        config.effective_effort_for_image(width, height, usize::from(color_type.channels()));

    let mut write_meta = png_write_meta(metadata, config)?;

    let w = width as usize;
    let h = height as usize;

    struct EncodePrep {
        gamut_bytes: Option<Vec<u8>>,
        nl_bytes: Option<Vec<u8>>,
        optimization: crate::optimize::OptimalEncoding,
    }

    let mut run_prepare = |stage_pulse: &dyn how_far::Pulse| -> crate::error::Result<EncodePrep> {
        stage_pulse.check().map_err(|e| at!(PngError::from(e)))?;
        // Gamut downcast: rewrite a wider-gamut buffer into sRGB primaries
        // when every pixel fits losslessly. Gated on (a) the explicit flag,
        // (b) compression.effort() >= 7 (this pass is more expensive than
        // the byte-level predicates per CLAUDE.md design), (c) 8-bit RGB or
        // RGBA, and (d) a detectable source gamut from cICP. On success the
        // rewritten buffer takes over and wide-gamut metadata is dropped.
        let mut gamut_bytes = None;
        let bytes = if config.downcast.gamut_downcast
            && effort >= 7
            && bit_depth == BitDepth::Eight
            && (color_type == ColorType::Rgb || color_type == ColorType::Rgba)
            && let Some(cicp) = write_meta.cicp
            && let Some(src_gamut) = crate::gamut::SourceGamut::from_cicp(cicp)
        {
            let downcast = match color_type {
                ColorType::Rgb => crate::gamut::try_downcast_rgb8_to_srgb(bytes, src_gamut),
                ColorType::Rgba => crate::gamut::try_downcast_rgba8_to_srgb(bytes, src_gamut),
                _ => None,
            };
            match downcast {
                Some(out) => {
                    gamut_bytes = Some(out);
                    // Re-tag as sRGB: drop wide-gamut signals.
                    write_meta.cicp = None;
                    write_meta.chromaticities = None;
                    write_meta.source_gamma = None;
                    if write_meta.srgb_intent.is_none() {
                        // Default to perceptual rendering intent.
                        write_meta.srgb_intent = Some(0);
                    }
                    gamut_bytes.as_deref().unwrap()
                }
                None => bytes,
            }
        } else {
            bytes
        };

        // Near-lossless: quantize LSBs for better compression (8-bit only)
        let mut nl_bytes = None;
        let bytes = if config.near_lossless_bits > 0 && bit_depth == BitDepth::Eight {
            let channels: usize = match color_type {
                ColorType::Grayscale => 1,
                ColorType::Rgb => 3,
                ColorType::GrayscaleAlpha => 2,
                ColorType::Rgba => 4,
            };
            nl_bytes = Some(crate::optimize::near_lossless_quantize(
                bytes,
                channels,
                config.near_lossless_bits,
            ));
            nl_bytes.as_deref().unwrap()
        } else {
            bytes
        };

        // Auto-optimize color type and bit depth (gated on downcast flags).
        let dc = &downcast_for_icc(&config.downcast, &write_meta);
        let optimization = match (color_type, bit_depth) {
            (ColorType::Rgba, BitDepth::Eight) => crate::optimize::optimize_rgba8(bytes, w, h, dc),
            (ColorType::Rgb, BitDepth::Eight) => crate::optimize::optimize_rgb8(bytes, w, h, dc),
            (ColorType::GrayscaleAlpha, BitDepth::Eight) => {
                crate::optimize::optimize_graya8(bytes, w, h, dc)
            }
            (_, BitDepth::Sixteen) => {
                crate::optimize::optimize_16bit(bytes, w, h, color_type.to_png_byte(), dc)
            }
            _ => crate::optimize::OptimalEncoding::Original,
        };
        if stage_pulse.may_report() || stage_pulse.may_stop() {
            stage_pulse.step(1).map_err(|e| at!(PngError::from(e)))?;
        }
        Ok(EncodePrep {
            gamut_bytes,
            nl_bytes,
            optimization,
        })
    };

    let run_compress = |stage_pulse: &dyn how_far::Pulse,
                        write_meta: &PngWriteMetadata<'_>,
                        prep: EncodePrep|
     -> crate::error::Result<Vec<u8>> {
        let EncodePrep {
            gamut_bytes,
            nl_bytes,
            optimization,
        } = prep;
        let effective_bytes = nl_bytes
            .as_deref()
            .or(gamut_bytes.as_deref())
            .unwrap_or(bytes);
        let cancel: &dyn Stop = stage_pulse;
        let encoded = match optimization {
            crate::optimize::OptimalEncoding::Indexed {
                palette_rgb,
                palette_alpha,
                indices,
            } => {
                let opts = config.compress_options(cancel, deadline, None);
                crate::encoder::write_indexed_png(
                    &indices,
                    width,
                    height,
                    &palette_rgb,
                    palette_alpha.as_deref(),
                    write_meta,
                    effort,
                    opts,
                )?
            }
            crate::optimize::OptimalEncoding::Truecolor {
                bytes: opt_bytes,
                color_type: opt_ct,
                bit_depth: opt_bd,
                trns,
            } => {
                let opts = config.compress_options(cancel, deadline, None);
                crate::encoder::write_truecolor_png(
                    &opt_bytes,
                    width,
                    height,
                    opt_ct,
                    opt_bd,
                    trns.as_deref(),
                    write_meta,
                    effort,
                    opts,
                )?
            }
            crate::optimize::OptimalEncoding::Original => {
                let opts = config.compress_options(cancel, deadline, None);
                crate::encoder::write_truecolor_png(
                    effective_bytes,
                    width,
                    height,
                    color_type.to_png_byte(),
                    bit_depth.to_png_byte(),
                    None,
                    write_meta,
                    effort,
                    opts,
                )?
            }
        };
        if stage_pulse.may_report() || stage_pulse.may_stop() {
            stage_pulse
                .step(u64::from(height).max(1))
                .map_err(|e| at!(PngError::from(e)))?;
        }
        Ok(encoded)
    };

    if !pulse.may_report() {
        let prep = run_prepare(pulse)?;
        return run_compress(pulse, &write_meta, prep);
    }

    let (mut stages, [prepare_key, compress_key]) = Stages::define(
        pulse,
        [
            PhaseSpec::new("prepare", 1, Total::Exact(1)),
            PhaseSpec::new("compress", 3, Total::Exact(u64::from(height).max(1))),
        ],
    );

    let prepare_stage = stages.begin(prepare_key);
    let prep = prepare_stage.complete_with_classified(crate::error::is_stop_err, |stage_pulse| {
        run_prepare(stage_pulse)
    });
    let prep = match prep {
        Ok(v) => v,
        Err(e) => {
            return stages.complete_classified(Err(e), crate::error::is_stop_err);
        }
    };

    let compress_stage = stages.begin(compress_key);
    let out = compress_stage.complete_with_classified(crate::error::is_stop_err, |stage_pulse| {
        run_compress(stage_pulse, &write_meta, prep)
    });
    stages.complete_classified(out, crate::error::is_stop_err)
}

/// Encode RGB8 pixels to PNG, returning per-phase compression statistics.
#[cfg(feature = "_dev")]
pub fn encode_rgb8_with_stats(
    img: PixelView<'_>,
    metadata: Option<&Metadata>,
    config: &PngEncoderConfig,
    pulse: Option<&dyn how_far::Pulse>,
) -> crate::error::Result<(Vec<u8>, crate::encoder::PhaseStats)> {
    let cancel = pulse.unwrap_or(&how_far::NoPulse);
    crate::pixel::require_layout(img.format(), SampleLayout::RGB8)?;
    let (config, metadata) = bind_view(&img, config, metadata)?;
    let bytes = packed_bytes(&img, cancel)?;
    encode_raw_with_stats(
        &bytes,
        img.width(),
        img.height(),
        ColorType::Rgb,
        BitDepth::Eight,
        metadata.as_ref(),
        &config,
        cancel,
        config.compression_deadline(),
    )
}

/// Encode RGBA8 pixels to PNG, returning per-phase compression statistics.
#[cfg(feature = "_dev")]
pub fn encode_rgba8_with_stats(
    img: PixelView<'_>,
    metadata: Option<&Metadata>,
    config: &PngEncoderConfig,
    pulse: Option<&dyn how_far::Pulse>,
) -> crate::error::Result<(Vec<u8>, crate::encoder::PhaseStats)> {
    let cancel = pulse.unwrap_or(&how_far::NoPulse);
    crate::pixel::require_layout(img.format(), SampleLayout::RGBA8)?;
    let (config, metadata) = bind_view(&img, config, metadata)?;
    let bytes = packed_bytes(&img, cancel)?;
    encode_raw_with_stats(
        &bytes,
        img.width(),
        img.height(),
        ColorType::Rgba,
        BitDepth::Eight,
        metadata.as_ref(),
        &config,
        cancel,
        config.compression_deadline(),
    )
}

/// Low-level encode with stats: raw bytes to PNG with per-phase timing.
///
/// Applies the same auto-optimization as `encode` (color type reduction,
/// bit depth reduction, auto-indexing).
#[cfg(feature = "_dev")]
#[allow(clippy::too_many_arguments)]
fn encode_raw_with_stats(
    bytes: &[u8],
    width: u32,
    height: u32,
    color_type: ColorType,
    bit_depth: BitDepth,
    metadata: Option<&Metadata>,
    config: &PngEncoderConfig,
    cancel: &dyn Stop,
    deadline: &dyn Stop,
) -> crate::error::Result<(Vec<u8>, crate::encoder::PhaseStats)> {
    let effort = config.compression.effort();

    let write_meta = png_write_meta(metadata, config)?;

    let w = width as usize;
    let h = height as usize;

    // Near-lossless: quantize LSBs for better compression (8-bit only)
    let nl_bytes;
    let bytes = if config.near_lossless_bits > 0 && bit_depth == BitDepth::Eight {
        let channels: usize = match color_type {
            ColorType::Grayscale => 1,
            ColorType::Rgb => 3,
            ColorType::GrayscaleAlpha => 2,
            ColorType::Rgba => 4,
        };
        nl_bytes =
            crate::optimize::near_lossless_quantize(bytes, channels, config.near_lossless_bits);
        &nl_bytes
    } else {
        bytes
    };

    // Determine optimal encoding (same logic as encode_raw)
    let downcast = downcast_for_icc(&config.downcast, &write_meta);
    let (eff_bytes, eff_ct, eff_bd, eff_trns) = match (color_type, bit_depth) {
        (ColorType::Rgba, BitDepth::Eight) => {
            match crate::optimize::optimize_rgba8(bytes, w, h, &downcast) {
                crate::optimize::OptimalEncoding::Truecolor {
                    bytes: ob,
                    color_type: ct,
                    bit_depth: bd,
                    trns,
                } => (Some(ob), ct, bd, trns),
                crate::optimize::OptimalEncoding::Indexed { .. } => {
                    // Stats path doesn't support indexed; fall through to truecolor
                    (
                        None,
                        color_type.to_png_byte(),
                        bit_depth.to_png_byte(),
                        None,
                    )
                }
                crate::optimize::OptimalEncoding::Original => (
                    None,
                    color_type.to_png_byte(),
                    bit_depth.to_png_byte(),
                    None,
                ),
            }
        }
        (ColorType::Rgb, BitDepth::Eight) => {
            match crate::optimize::optimize_rgb8(bytes, w, h, &downcast) {
                crate::optimize::OptimalEncoding::Truecolor {
                    bytes: ob,
                    color_type: ct,
                    bit_depth: bd,
                    trns,
                } => (Some(ob), ct, bd, trns),
                _ => (
                    None,
                    color_type.to_png_byte(),
                    bit_depth.to_png_byte(),
                    None,
                ),
            }
        }
        (ColorType::GrayscaleAlpha, BitDepth::Eight) => {
            match crate::optimize::optimize_graya8(bytes, w, h, &downcast) {
                crate::optimize::OptimalEncoding::Truecolor {
                    bytes: ob,
                    color_type: ct,
                    bit_depth: bd,
                    trns,
                } => (Some(ob), ct, bd, trns),
                _ => (
                    None,
                    color_type.to_png_byte(),
                    bit_depth.to_png_byte(),
                    None,
                ),
            }
        }
        (_, BitDepth::Sixteen) => {
            match crate::optimize::optimize_16bit(bytes, w, h, color_type.to_png_byte(), &downcast)
            {
                crate::optimize::OptimalEncoding::Truecolor {
                    bytes: ob,
                    color_type: ct,
                    bit_depth: bd,
                    trns,
                } => (Some(ob), ct, bd, trns),
                _ => (
                    None,
                    color_type.to_png_byte(),
                    bit_depth.to_png_byte(),
                    None,
                ),
            }
        }
        _ => (
            None,
            color_type.to_png_byte(),
            bit_depth.to_png_byte(),
            None,
        ),
    };

    let pixel_data = eff_bytes.as_deref().unwrap_or(bytes);
    let opts = config.compress_options(cancel, deadline, None);

    let mut stats = crate::encoder::PhaseStats::default();
    let png = crate::encoder::write_truecolor_png_with_stats(
        pixel_data,
        width,
        height,
        eff_ct,
        eff_bd,
        eff_trns.as_deref(),
        &write_meta,
        effort,
        opts,
        &mut stats,
    )?;
    Ok((png, stats))
}

/// Byte-swap native-endian u16 samples to big-endian for PNG.
#[cfg(test)]
fn native_to_be_16(native: &[u8]) -> Vec<u8> {
    if cfg!(target_endian = "big") {
        return native.to_vec();
    }
    let mut out = native.to_vec();
    for chunk in out.as_chunks_mut::<2>().0.iter_mut() {
        chunk.swap(0, 1);
    }
    out
}

// ── APNG encoding ───────────────────────────────────────────────────

/// Internal wire-order rows, after stride removal and byte swapping.
#[derive(Clone, Copy)]
pub(crate) struct PackedFrame<'a> {
    pub pixels: &'a [u8],
    pub delay_num: u16,
    pub delay_den: u16,
}

/// A single frame for APNG encoding.
///
/// All frames must have the same size and RGBA8 or native-endian RGBA16 format.
/// The encoder computes delta regions internally.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ApngFrameInput<'a> {
    /// Canvas-sized pixels, including their color and stride.
    pub pixels: PixelView<'a>,
    /// Numerator of the frame delay fraction (in seconds).
    pub delay_num: u16,
    /// Denominator of the frame delay fraction.
    /// Per the APNG spec, 0 is treated as 100 (i.e., delay_num/100 seconds).
    pub delay_den: u16,
}

impl<'a> ApngFrameInput<'a> {
    /// Create a new APNG frame input.
    #[must_use]
    pub fn new(pixels: PixelView<'a>, delay_num: u16, delay_den: u16) -> Self {
        Self {
            pixels,
            delay_num,
            delay_den,
        }
    }
}

pub(crate) fn canvas<'a>(
    frames: &'a [ApngFrameInput<'_>],
) -> crate::error::Result<&'a PixelView<'a>> {
    let first = &frames
        .first()
        .ok_or_else(|| {
            at!(PngError::InvalidInput(
                "APNG requires at least one frame".into()
            ))
        })?
        .pixels;
    for frame in &frames[1..] {
        let p = &frame.pixels;
        if p.width() != first.width()
            || p.height() != first.height()
            || p.format() != first.format()
            || p.hdr() != first.hdr()
            || p.orientation() != first.orientation()
            || p.origin() != first.origin()
        {
            return Err(at!(PngError::InvalidBuffer(
                "APNG frames must share dimensions, orientation, format, origin and HDR metadata"
                    .into()
            )));
        }
    }
    Ok(first)
}

pub(crate) fn encode_apng_with(
    frames: &[ApngFrameInput<'_>],
    num_plays: u32,
    config: &PngEncoderConfig,
    metadata: Option<&Metadata>,
    pulse: Option<&dyn how_far::Pulse>,
) -> crate::error::Result<Vec<u8>> {
    let cancel = pulse.unwrap_or(&how_far::NoPulse);
    let first = canvas(frames)?;
    let depth = match first.format().layout() {
        SampleLayout::RGBA8 => 8,
        SampleLayout::RGBA16 => 16,
        _ => {
            return Err(at!(PngError::InvalidBuffer(
                "expected RGBA8 or RGBA16 frames".into()
            )));
        }
    };
    let (encode, metadata) = bind_view(first, config, metadata)?;
    let storage = frames
        .iter()
        .map(|f| packed_bytes(&f.pixels, cancel))
        .collect::<crate::error::Result<Vec<_>>>()?;
    let packed: Vec<_> = frames
        .iter()
        .zip(&storage)
        .map(|(f, bytes)| PackedFrame {
            pixels: bytes,
            delay_num: f.delay_num,
            delay_den: f.delay_den,
        })
        .collect();
    encode_apng_depth(
        &packed,
        first.width(),
        first.height(),
        depth,
        num_plays,
        &encode,
        metadata.as_ref(),
        cancel,
        encode.compression_deadline(),
    )
}

/// The metadata chunks an APNG carries, from the encode configuration and
/// the job's metadata (builder values win when set).
pub(crate) fn apng_write_meta<'a>(
    encode: &'a PngEncoderConfig,
    metadata: Option<&'a Metadata>,
) -> crate::error::Result<PngWriteMetadata<'a>> {
    png_write_meta(metadata, encode)
}

/// Internal typed-adapter seam: 16-bit frame buffers are already big endian.
#[allow(clippy::too_many_arguments)]
fn encode_apng_depth(
    frames: &[PackedFrame<'_>],
    canvas_width: u32,
    canvas_height: u32,
    bit_depth: u8,
    num_plays: u32,
    encode: &PngEncoderConfig,
    metadata: Option<&Metadata>,
    cancel: &dyn Stop,
    deadline: &dyn Stop,
) -> crate::error::Result<Vec<u8>> {
    // Validation
    if frames.is_empty() {
        return Err(at!(PngError::InvalidInput(
            "APNG requires at least one frame".into(),
        )));
    }
    if canvas_width == 0
        || canvas_height == 0
        || canvas_width > 0x7fff_ffff
        || canvas_height > 0x7fff_ffff
    {
        return Err(at!(PngError::InvalidInput(
            "invalid APNG canvas dimensions".into()
        )));
    }
    if !matches!(bit_depth, 8 | 16) {
        return Err(at!(PngError::InvalidInput(
            "APNG requires 8- or 16-bit samples".into()
        )));
    }
    let expected_len = (canvas_width as usize)
        .checked_mul(canvas_height as usize)
        .and_then(|n| n.checked_mul(usize::from(bit_depth) / 2))
        .ok_or_else(|| at!(PngError::OutOfMemory("APNG frame size overflow".into())))?;
    for (i, frame) in frames.iter().enumerate() {
        if frame.pixels.len() < expected_len {
            return Err(at!(PngError::InvalidBuffer(alloc::format!(
                "frame {i}: pixel buffer too small: need {expected_len}, got {}",
                frame.pixels.len()
            ))));
        }
    }

    let effort = encode.compression.effort();
    let write_meta = apng_write_meta(encode, metadata)?;

    crate::encoder::apng::encode_apng_truecolor_depth(
        frames,
        canvas_width,
        canvas_height,
        bit_depth,
        &write_meta,
        num_plays,
        effort,
        encode.preserve_transparent_rgb,
        encode.downcast.rgba_to_rgb,
        if encode.parallel && encode.max_threads != 1 {
            encode.max_threads
        } else {
            1
        },
        cancel,
        deadline,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::{AncillaryPosition, OwnedAncillaryChunk};
    use crate::decode::PngChromaticities;
    use enough::Unstoppable;
    use imgref::Img;

    type EncodeConfig = PngEncoderConfig;

    fn encode_rgb8(
        img: PixelView<'_>,
        metadata: Option<&Metadata>,
        config: &PngEncoderConfig,
        pulse: Option<&dyn how_far::Pulse>,
    ) -> crate::error::Result<Vec<u8>> {
        crate::pixel::require_layout(img.format(), SampleLayout::RGB8)?;
        encode_view_with(img, metadata, config, pulse)
    }

    fn encode_rgba8(
        img: PixelView<'_>,
        metadata: Option<&Metadata>,
        config: &PngEncoderConfig,
        pulse: Option<&dyn how_far::Pulse>,
    ) -> crate::error::Result<Vec<u8>> {
        crate::pixel::require_layout(img.format(), SampleLayout::RGBA8)?;
        encode_view_with(img, metadata, config, pulse)
    }

    fn encode_gray8(
        img: PixelView<'_>,
        metadata: Option<&Metadata>,
        config: &PngEncoderConfig,
        pulse: Option<&dyn how_far::Pulse>,
    ) -> crate::error::Result<Vec<u8>> {
        crate::pixel::require_layout(img.format(), SampleLayout::GRAY8)?;
        encode_view_with(img, metadata, config, pulse)
    }

    fn encode_rgb16(
        img: PixelView<'_>,
        metadata: Option<&Metadata>,
        config: &PngEncoderConfig,
        pulse: Option<&dyn how_far::Pulse>,
    ) -> crate::error::Result<Vec<u8>> {
        crate::pixel::require_layout(img.format(), SampleLayout::RGB16)?;
        encode_view_with(img, metadata, config, pulse)
    }

    fn encode_rgba16(
        img: PixelView<'_>,
        metadata: Option<&Metadata>,
        config: &PngEncoderConfig,
        pulse: Option<&dyn how_far::Pulse>,
    ) -> crate::error::Result<Vec<u8>> {
        crate::pixel::require_layout(img.format(), SampleLayout::RGBA16)?;
        encode_view_with(img, metadata, config, pulse)
    }

    fn encode_gray16(
        img: PixelView<'_>,
        metadata: Option<&Metadata>,
        config: &PngEncoderConfig,
        pulse: Option<&dyn how_far::Pulse>,
    ) -> crate::error::Result<Vec<u8>> {
        crate::pixel::require_layout(img.format(), SampleLayout::GRAY16)?;
        encode_view_with(img, metadata, config, pulse)
    }

    // ── PngEncoderConfig builder tests ──────────────────────────────

    #[test]
    fn encode_config_defaults() {
        let c = EncodeConfig::default();
        assert_eq!(c.compression(), Compression::Balanced);
        assert!(c.parallel());
        assert!(c.png_metadata().source_gamma().is_none());
        assert!(c.png_metadata().srgb_intent().is_none());
        assert!(c.png_metadata().chromaticities().is_none());
        assert_eq!(c.near_lossless_bits(), 0);
        // Downcast defaults: cheap predicates on, expensive ones off.
        assert!(c.downcast().rgba_to_rgb);
        assert!(c.downcast().rgb_to_gray);
        assert!(c.downcast().sub_byte_gray);
        assert!(c.downcast().indexed);
        assert!(c.downcast().alpha_to_trns);
        assert!(c.downcast().downcast_16_to_8_replicated);
        assert!(!c.downcast().downcast_16_to_8_low_zero);
        assert!(!c.downcast().gamut_downcast);
    }

    #[test]
    fn downcast_flags_none_disables_everything() {
        let f = DowncastFlags::none();
        assert!(!f.rgba_to_rgb);
        assert!(!f.rgb_to_gray);
        assert!(!f.sub_byte_gray);
        assert!(!f.indexed);
        assert!(!f.alpha_to_trns);
        assert!(!f.downcast_16_to_8_replicated);
        assert!(!f.downcast_16_to_8_low_zero);
        assert!(!f.gamut_downcast);
    }

    #[test]
    fn rgba8_with_downcast_flags_none_keeps_rgba() {
        // 4 RGBA pixels, all opaque, all gray — would normally become Gray8.
        // With downcast disabled, must stay RGBA8.
        let pixels: Vec<Rgba<u8>> = (0..4)
            .map(|i| Rgba {
                r: i * 30,
                g: i * 30,
                b: i * 30,
                a: 255,
            })
            .collect();
        let img = Img::new(pixels, 4, 1);
        let config = EncodeConfig::default()
            .with_compression(Compression::Fastest)
            .with_downcast(DowncastFlags::none());
        let encoded = encode_rgba8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::decode(&encoded).unwrap();
        // PNG color_type = RGBA, NOT gray.
        assert_eq!(
            decoded.info.color_type,
            crate::ColorType::Rgba,
            "downcast disabled — must stay RGBA"
        );
    }

    #[test]
    fn rgba8_p3_to_srgb_gamut_downcast_at_high_effort() {
        // RGBA8 buffer tagged Display P3 + sRGB transfer, with all pixels
        // landing inside sRGB gamut. With gamut_downcast=true and effort
        // 7+, the encoder should rewrite values into sRGB primaries and
        // emit an sRGB chunk (no cICP).
        use zencodec::{Cicp, Metadata};
        // Pixels chosen to be unambiguously in-sRGB for both interpretations.
        let pixels: Vec<Rgba<u8>> = (0..16)
            .map(|i| Rgba {
                r: 80 + (i * 3) as u8,
                g: 90 + (i * 2) as u8,
                b: 100 + i as u8,
                a: 255,
            })
            .collect();
        let img = Img::new(pixels.clone(), 4, 4);

        let metadata = Metadata::none().with_cicp(Cicp::DISPLAY_P3);

        // Disable indexed/sub-byte to keep the test observation simple.
        let flags = DowncastFlags {
            gamut_downcast: true,
            indexed: false,
            sub_byte_gray: false,
            alpha_to_trns: false,
            rgb_to_gray: false,
            ..Default::default()
        };

        let config = EncodeConfig::default()
            .with_compression(Compression::Fast) // effort 7
            .with_downcast(flags);

        let encoded = encode_rgba8(
            zenpixels::PixelView::from_imgref(
                img.as_ref(),
                zenpixels::ColorSpace::untagged(4, zenpixels::AlphaMode::Straight),
            )
            .unwrap(),
            Some(&metadata),
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::decode(&encoded).unwrap();
        // After downcast, the file should NOT carry P3 cICP.
        assert!(
            decoded.info.cicp.is_none() || decoded.info.cicp == Some(Cicp::SRGB),
            "expected sRGB tagging after gamut downcast, got cicp={:?}",
            decoded.info.cicp
        );
    }

    #[test]
    fn rgba8_p3_gamut_downcast_disabled_when_effort_too_low() {
        // Same buffer, gamut_downcast on but effort < 7 — must keep P3.
        use zencodec::{Cicp, Metadata};
        let pixels: Vec<Rgba<u8>> = (0..4)
            .map(|i| Rgba {
                r: 100 + i,
                g: 100,
                b: 100,
                a: 255,
            })
            .collect();
        let img = Img::new(pixels, 4, 1);
        let metadata = Metadata::none().with_cicp(Cicp::DISPLAY_P3);
        let flags = DowncastFlags {
            gamut_downcast: true,
            indexed: false,
            sub_byte_gray: false,
            alpha_to_trns: false,
            rgb_to_gray: false,
            ..Default::default()
        };
        let config = EncodeConfig::default()
            .with_compression(Compression::Turbo) // effort 2 < 7
            .with_downcast(flags);
        let encoded = encode_rgba8(
            zenpixels::PixelView::from_imgref(
                img.as_ref(),
                zenpixels::ColorSpace::untagged(4, zenpixels::AlphaMode::Straight),
            )
            .unwrap(),
            Some(&metadata),
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::decode(&encoded).unwrap();
        assert_eq!(
            decoded.info.cicp,
            Some(Cicp::DISPLAY_P3),
            "low effort must skip gamut downcast"
        );
    }

    #[test]
    fn rgba8_with_default_flags_downcasts_to_gray() {
        // Same buffer, default flags — should auto-downcast to grayscale.
        let pixels: Vec<Rgba<u8>> = (0..4)
            .map(|i| Rgba {
                r: i * 30,
                g: i * 30,
                b: i * 30,
                a: 255,
            })
            .collect();
        let img = Img::new(pixels, 4, 1);
        let config = EncodeConfig::default().with_compression(Compression::Fastest);
        let encoded = encode_rgba8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::decode(&encoded).unwrap();
        // Should be Gray or Indexed — both fine, just not RGBA.
        assert!(
            decoded.info.color_type == crate::ColorType::Grayscale
                || decoded.info.color_type == crate::ColorType::Indexed,
            "expected gray/indexed downcast, got color_type={:?}",
            decoded.info.color_type
        );
    }

    #[test]
    fn encode_config_with_parallel() {
        let c = EncodeConfig::default().with_parallel(true);
        assert!(c.parallel());
    }

    #[test]
    fn png_metadata_with_source_gamma() {
        let m = PngMetadata::new().with_source_gamma(Some(45455));
        assert_eq!(m.source_gamma(), Some(45455));
    }

    #[test]
    fn png_metadata_with_srgb_intent() {
        let m = PngMetadata::new().with_srgb_intent(Some(1));
        assert_eq!(m.srgb_intent(), Some(1));
    }

    #[test]
    fn png_metadata_with_chromaticities() {
        let chrm = PngChromaticities {
            white_x: 31270,
            white_y: 32900,
            red_x: 64000,
            red_y: 33000,
            green_x: 30000,
            green_y: 60000,
            blue_x: 15000,
            blue_y: 6000,
        };
        let m = PngMetadata::new().with_chromaticities(Some(chrm));
        assert_eq!(m.chromaticities().unwrap().red_x, 64000);
    }

    #[test]
    fn encode_config_with_near_lossless_bits() {
        let c = EncodeConfig::default().with_near_lossless_bits(2);
        assert_eq!(c.near_lossless_bits(), 2);
    }

    // ── Compression effort mapping ──────────────────────────────────

    #[test]
    fn compression_effort_mapping() {
        assert_eq!(Compression::None.effort(), 0);
        assert_eq!(Compression::Fastest.effort(), 1);
        assert_eq!(Compression::Turbo.effort(), 2);
        assert_eq!(Compression::Fast.effort(), 7);
        assert_eq!(Compression::Balanced.effort(), 13);
        assert_eq!(Compression::Thorough.effort(), 17);
        assert_eq!(Compression::High.effort(), 19);
        assert_eq!(Compression::Aggressive.effort(), 22);
        assert_eq!(Compression::Intense.effort(), 24);
        assert_eq!(Compression::Crush.effort(), 27);
        assert_eq!(Compression::Maniac.effort(), 30);
        assert_eq!(Compression::Brag.effort(), 31);
        assert_eq!(Compression::Minutes.effort(), 200);
        assert_eq!(Compression::Effort(15).effort(), 15);
        assert_eq!(Compression::Effort(500).effort(), 200); // clamped
    }

    // ── Encode roundtrip at various effort levels ───────────────────

    fn small_rgb_image() -> (Vec<Rgb<u8>>, usize, usize) {
        let w = 8;
        let h = 4;
        let pixels: Vec<Rgb<u8>> = (0..w * h)
            .map(|i| Rgb {
                r: (i * 7) as u8,
                g: (i * 13) as u8,
                b: (i * 23) as u8,
            })
            .collect();
        (pixels, w, h)
    }

    fn small_rgba_image() -> (Vec<Rgba<u8>>, usize, usize) {
        let w = 8;
        let h = 4;
        let pixels: Vec<Rgba<u8>> = (0..w * h)
            .map(|i| Rgba {
                r: (i * 7) as u8,
                g: (i * 13) as u8,
                b: (i * 23) as u8,
                a: if i % 4 == 0 { 0 } else { 255 },
            })
            .collect();
        (pixels, w, h)
    }

    fn roundtrip_rgb(config: &EncodeConfig) {
        let (pixels, w, h) = small_rgb_image();
        let img = Img::new(pixels.clone(), w, h);
        let encoded = encode_rgb8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB).unwrap(),
            None,
            config,
            None,
        )
        .unwrap();
        assert!(encoded[..8] == [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]);
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, w as u32);
        assert_eq!(decoded.info.height, h as u32);
        // Pixel-perfect verification
        let raw = decoded
            .pixels
            .as_view()
            .to_contiguous_bytes()
            .unwrap()
            .into_owned();
        let expected: Vec<u8> = pixels.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
        assert_eq!(raw, expected);
    }

    #[test]
    fn roundtrip_effort_0_store() {
        roundtrip_rgb(&EncodeConfig::default().with_compression(Compression::None));
    }

    #[test]
    fn roundtrip_effort_1_fastest() {
        roundtrip_rgb(&EncodeConfig::default().with_compression(Compression::Fastest));
    }

    #[test]
    fn roundtrip_effort_2_turbo() {
        roundtrip_rgb(&EncodeConfig::default().with_compression(Compression::Turbo));
    }

    #[test]
    fn roundtrip_effort_7_fast() {
        roundtrip_rgb(&EncodeConfig::default().with_compression(Compression::Fast));
    }

    #[test]
    fn roundtrip_effort_13_balanced() {
        roundtrip_rgb(&EncodeConfig::default().with_compression(Compression::Balanced));
    }

    #[test]
    fn roundtrip_effort_17_thorough() {
        roundtrip_rgb(&EncodeConfig::default().with_compression(Compression::Thorough));
    }

    #[test]
    fn roundtrip_rgba_with_transparency() {
        let (pixels, w, h) = small_rgba_image();
        let img = Img::new(pixels.clone(), w, h);
        let config = EncodeConfig::default().with_compression(Compression::Fast);
        let encoded = encode_rgba8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, w as u32);
        assert!(decoded.info.has_alpha);
        // Verify pixels: opaque pixels exact, transparent pixels preserve alpha
        let raw = decoded
            .pixels
            .as_view()
            .to_contiguous_bytes()
            .unwrap()
            .into_owned();
        assert_eq!(raw.len(), w * h * 4);
        for (i, px) in pixels.iter().enumerate() {
            let off = i * 4;
            if px.a == 255 {
                assert_eq!(raw[off], px.r, "pixel {i} R");
                assert_eq!(raw[off + 1], px.g, "pixel {i} G");
                assert_eq!(raw[off + 2], px.b, "pixel {i} B");
            }
            assert_eq!(raw[off + 3], px.a, "pixel {i} A");
        }
    }

    #[test]
    fn roundtrip_gray8() {
        let pixels: Vec<Gray<u8>> = (0..32).map(|i| Gray(i * 8)).collect();
        let img = Img::new(pixels.clone(), 8, 4);
        let config = EncodeConfig::default().with_compression(Compression::Fast);
        let encoded = encode_gray8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::GRAY_SRGB)
                .unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, 8);
        assert!(!decoded.info.has_alpha);
        let raw = decoded
            .pixels
            .as_view()
            .to_contiguous_bytes()
            .unwrap()
            .into_owned();
        let expected: Vec<u8> = pixels.iter().map(|p| p.value()).collect();
        assert_eq!(raw, expected);
    }

    #[test]
    fn roundtrip_rgb16() {
        let pixels: Vec<Rgb<u16>> = (0..32)
            .map(|i| Rgb {
                r: i * 2048 + 1,
                g: i * 1024 + 3,
                b: i * 512 + 7,
            })
            .collect();
        let img = Img::new(pixels.clone(), 8, 4);
        let config = EncodeConfig::default().with_compression(Compression::Fastest);
        let encoded = encode_rgb16(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB).unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, 8);
        let raw = decoded
            .pixels
            .as_view()
            .to_contiguous_bytes()
            .unwrap()
            .into_owned();
        let expected: Vec<u8> = pixels
            .iter()
            .flat_map(|p| [p.r.to_ne_bytes(), p.g.to_ne_bytes(), p.b.to_ne_bytes()].concat())
            .collect();
        assert_eq!(raw, expected);
    }

    #[test]
    fn roundtrip_rgba16() {
        let pixels: Vec<Rgba<u16>> = (0..32)
            .map(|i| Rgba {
                r: i * 2048 + 1,
                g: i * 1024 + 3,
                b: i * 512 + 7,
                a: 65535,
            })
            .collect();
        let img = Img::new(pixels.clone(), 8, 4);
        let config = EncodeConfig::default().with_compression(Compression::Fastest);
        let encoded = encode_rgba16(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, 8);
        let raw = decoded
            .pixels
            .as_view()
            .to_contiguous_bytes()
            .unwrap()
            .into_owned();
        let expected: Vec<u8> = pixels
            .iter()
            .flat_map(|p| {
                [
                    p.r.to_ne_bytes(),
                    p.g.to_ne_bytes(),
                    p.b.to_ne_bytes(),
                    p.a.to_ne_bytes(),
                ]
                .concat()
            })
            .collect();
        assert_eq!(raw, expected);
    }

    #[test]
    fn roundtrip_gray16() {
        let pixels: Vec<Gray<u16>> = (0..32).map(|i| Gray(i * 2048 + 5)).collect();
        let img = Img::new(pixels.clone(), 8, 4);
        let config = EncodeConfig::default().with_compression(Compression::Fastest);
        let encoded = encode_gray16(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::GRAY_SRGB)
                .unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, 8);
        let raw = decoded
            .pixels
            .as_view()
            .to_contiguous_bytes()
            .unwrap()
            .into_owned();
        let expected: Vec<u8> = pixels
            .iter()
            .flat_map(|p| p.value().to_ne_bytes())
            .collect();
        assert_eq!(raw, expected);
    }

    #[test]
    fn near_lossless_produces_valid_output() {
        let (pixels, w, h) = small_rgb_image();
        let img = Img::new(pixels.clone(), w, h);
        let encoded = encode_rgb8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB).unwrap(),
            None,
            &EncodeConfig::default()
                .with_compression(Compression::Fastest)
                .with_near_lossless_bits(3),
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, w as u32);
        // With 3 near-lossless bits, max error per sample is 2^2 = 4
        let raw = decoded
            .pixels
            .as_view()
            .to_contiguous_bytes()
            .unwrap()
            .into_owned();
        for (i, px) in pixels.iter().enumerate() {
            let off = i * 3;
            assert!(
                (raw[off] as i16 - px.r as i16).unsigned_abs() <= 4,
                "pixel {i} R"
            );
            assert!(
                (raw[off + 1] as i16 - px.g as i16).unsigned_abs() <= 4,
                "pixel {i} G"
            );
            assert!(
                (raw[off + 2] as i16 - px.b as i16).unsigned_abs() <= 4,
                "pixel {i} B"
            );
        }
    }

    // ── APNG encoding ───────────────────────────────────────────────

    #[test]
    fn apng_frame_input_new() {
        let pixels = vec![0u8; 16 * 16 * 4];
        let frame = ApngFrameInput::new(
            zenpixels::PixelView::from_bytes(&pixels, 16, 16, zenpixels::PixelFormat::RGBA8_SRGB)
                .unwrap(),
            100,
            1000,
        );
        assert_eq!(frame.delay_num, 100);
        assert_eq!(frame.delay_den, 1000);
    }

    #[test]
    fn apng_empty_frames_error() {
        let config = EncodeConfig::default();
        let result = config.encode_request().encode_apng(&[], 0);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("at least one frame")
        );
    }

    #[test]
    fn apng_buffer_too_small_error() {
        let config = EncodeConfig::default();
        let small_buf = vec![0u8; 10];
        assert!(
            PixelView::from_bytes(&small_buf, 16, 16, zenpixels::PixelFormat::RGBA8_SRGB).is_err()
        );
        let frames = [PackedFrame {
            pixels: &small_buf,
            delay_num: 100,
            delay_den: 1000,
        }];
        let result = encode_apng_depth(
            &frames,
            16,
            16,
            8,
            0,
            &config,
            None,
            &Unstoppable,
            &Unstoppable,
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("too small"));
    }

    #[test]
    fn apng_single_frame_roundtrip() {
        let w = 4u32;
        let h = 4u32;
        let pixels = vec![128u8; (w * h * 4) as usize];
        let frames = [ApngFrameInput::new(
            zenpixels::PixelView::from_bytes(&pixels, w, h, zenpixels::PixelFormat::RGBA8_SRGB)
                .unwrap(),
            100,
            1000,
        )];
        let config = EncodeConfig::default().with_compression(Compression::Fastest);
        let encoded = config.encode_request().encode_apng(&frames, 0).unwrap();
        assert!(encoded.data()[..8] == [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]);
        // Decode APNG and verify frame pixels
        let apng = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode_apng(encoded.data())
            .unwrap();
        assert_eq!(apng.frames.len(), 1);
        let frame_bytes = apng.frames[0]
            .pixels
            .as_view()
            .to_contiguous_bytes()
            .unwrap()
            .into_owned();
        // All pixels are (128, 128, 128, 128)
        for chunk in frame_bytes.chunks(4) {
            assert_eq!(chunk, &[128, 128, 128, 128]);
        }
    }

    // ── Color type and bit depth ────────────────────────────────────

    #[test]
    fn color_type_to_png_byte() {
        assert_eq!(ColorType::Grayscale.to_png_byte(), 0);
        assert_eq!(ColorType::Rgb.to_png_byte(), 2);
        assert_eq!(ColorType::GrayscaleAlpha.to_png_byte(), 4);
        assert_eq!(ColorType::Rgba.to_png_byte(), 6);
    }

    #[test]
    fn bit_depth_to_png_byte() {
        assert_eq!(BitDepth::Eight.to_png_byte(), 8);
        assert_eq!(BitDepth::Sixteen.to_png_byte(), 16);
    }

    // ── Native to BE byte swap ──────────────────────────────────────

    #[test]
    fn native_to_be_16_involution() {
        let original = vec![0x12u8, 0x34, 0x56, 0x78];
        let be = native_to_be_16(&original);
        let back = native_to_be_16(&be);
        assert_eq!(original, back);
    }

    // ── Parallel encoding ───────────────────────────────────────────

    #[test]
    #[cfg(not(target_arch = "wasm32"))] // uses parallel threading
    fn parallel_encoding_produces_valid_png() {
        let (pixels, w, h) = small_rgb_image();
        let img = Img::new(pixels, w, h);
        let config = EncodeConfig::default()
            .with_compression(Compression::Balanced)
            .with_parallel(true);
        let encoded = encode_rgb8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB).unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, w as u32);
    }

    // ── Additional effort tiers (cover compress.rs branches) ────────

    #[test]
    fn roundtrip_effort_3() {
        roundtrip_rgb(&EncodeConfig::default().with_compression(Compression::Effort(3)));
    }

    #[test]
    fn roundtrip_effort_4() {
        roundtrip_rgb(&EncodeConfig::default().with_compression(Compression::Effort(4)));
    }

    #[test]
    fn roundtrip_effort_5() {
        roundtrip_rgb(&EncodeConfig::default().with_compression(Compression::Effort(5)));
    }

    #[test]
    fn roundtrip_effort_6() {
        roundtrip_rgb(&EncodeConfig::default().with_compression(Compression::Effort(6)));
    }

    #[test]
    fn roundtrip_effort_8() {
        roundtrip_rgb(&EncodeConfig::default().with_compression(Compression::Effort(8)));
    }

    #[test]
    fn roundtrip_effort_9() {
        roundtrip_rgb(&EncodeConfig::default().with_compression(Compression::Effort(9)));
    }

    #[test]
    fn roundtrip_effort_10() {
        roundtrip_rgb(&EncodeConfig::default().with_compression(Compression::Effort(10)));
    }

    #[test]
    fn roundtrip_effort_11() {
        roundtrip_rgb(&EncodeConfig::default().with_compression(Compression::Effort(11)));
    }

    #[test]
    fn roundtrip_effort_12() {
        roundtrip_rgb(&EncodeConfig::default().with_compression(Compression::Effort(12)));
    }

    #[test]
    fn roundtrip_effort_14() {
        roundtrip_rgb(&EncodeConfig::default().with_compression(Compression::Effort(14)));
    }

    #[test]
    fn roundtrip_effort_15() {
        roundtrip_rgb(&EncodeConfig::default().with_compression(Compression::Effort(15)));
    }

    #[test]
    fn roundtrip_effort_16() {
        roundtrip_rgb(&EncodeConfig::default().with_compression(Compression::Effort(16)));
    }

    #[test]
    fn roundtrip_effort_19_high() {
        roundtrip_rgb(&EncodeConfig::default().with_compression(Compression::High));
    }

    #[test]
    #[ignore = "high-effort compression; run with --ignored"]
    fn roundtrip_effort_22_aggressive() {
        roundtrip_rgb(&EncodeConfig::default().with_compression(Compression::Aggressive));
    }

    // ── Monotonicity: higher effort must not produce larger output ──

    #[test]
    fn monotonicity_effort_0_through_17() {
        let (pixels, w, h) = small_rgb_image();
        let img = Img::new(pixels, w, h);
        let mut prev_size = usize::MAX;
        for effort in [0, 1, 2, 7, 13, 17] {
            let config = EncodeConfig::default().with_compression(Compression::Effort(effort));
            let encoded = encode_rgb8(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB)
                    .unwrap(),
                None,
                &config,
                None,
            )
            .unwrap();
            // At effort 0 (store), output is larger; but from effort 1+, should be monotonic
            if effort > 0 && prev_size < usize::MAX {
                assert!(
                    encoded.len() <= prev_size,
                    "effort {effort} produced {} bytes, worse than previous {} bytes",
                    encoded.len(),
                    prev_size
                );
            }
            if effort > 0 {
                prev_size = encoded.len();
            }
        }
    }

    // ── Near-lossless with RGBA (exercises transparent pixel zeroing) ──

    #[test]
    fn near_lossless_rgba() {
        let (pixels, w, h) = small_rgba_image();
        let img = Img::new(pixels.clone(), w, h);
        let config = EncodeConfig::default()
            .with_compression(Compression::Fast)
            .with_near_lossless_bits(2);
        let encoded = encode_rgba8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, w as u32);
        // Alpha must be exact; RGB bounded error
        let raw = decoded
            .pixels
            .as_view()
            .to_contiguous_bytes()
            .unwrap()
            .into_owned();
        for (i, px) in pixels.iter().enumerate() {
            let off = i * 4;
            assert_eq!(raw[off + 3], px.a, "pixel {i} alpha must be exact");
            if px.a == 255 {
                assert!(
                    (raw[off] as i16 - px.r as i16).unsigned_abs() <= 4,
                    "pixel {i} R"
                );
                assert!(
                    (raw[off + 1] as i16 - px.g as i16).unsigned_abs() <= 4,
                    "pixel {i} G"
                );
                assert!(
                    (raw[off + 2] as i16 - px.b as i16).unsigned_abs() <= 4,
                    "pixel {i} B"
                );
            }
        }
    }

    // ── Gray near-lossless ──────────────────────────────────────────

    #[test]
    fn near_lossless_gray() {
        let pixels: Vec<Gray<u8>> = (0..32).map(|i| Gray(i * 8)).collect();
        let img = Img::new(pixels.clone(), 8, 4);
        let config = EncodeConfig::default()
            .with_compression(Compression::Fast)
            .with_near_lossless_bits(2);
        let encoded = encode_gray8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::GRAY_SRGB)
                .unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, 8);
        let raw = decoded
            .pixels
            .as_view()
            .to_contiguous_bytes()
            .unwrap()
            .into_owned();
        for (i, px) in pixels.iter().enumerate() {
            assert!(
                (raw[i] as i16 - px.value() as i16).unsigned_abs() <= 4,
                "pixel {i}"
            );
        }
    }

    // ── Metadata roundtrip ──────────────────────────────────────────

    #[test]
    fn encode_with_gama_chrm() {
        let (pixels, w, h) = small_rgb_image();
        let img = Img::new(pixels, w, h);
        let chrm = PngChromaticities {
            white_x: 31270,
            white_y: 32900,
            red_x: 64000,
            red_y: 33000,
            green_x: 30000,
            green_y: 60000,
            blue_x: 15000,
            blue_y: 6000,
        };
        let config = EncodeConfig::default()
            .with_compression(Compression::Fastest)
            .with_png_metadata(
                PngMetadata::new()
                    .with_source_gamma(Some(45455))
                    .with_chromaticities(Some(chrm)),
            );
        let encoded = encode_rgb8(
            zenpixels::PixelView::from_imgref(
                img.as_ref(),
                zenpixels::ColorSpace::untagged(3, zenpixels::AlphaMode::None),
            )
            .unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.source_gamma, Some(45455));
        assert_eq!(decoded.info.chromaticities.unwrap().red_x, 64000);
    }

    #[test]
    fn encode_with_srgb_intent() {
        let (pixels, w, h) = small_rgb_image();
        let img = Img::new(pixels, w, h);
        let config = EncodeConfig::default()
            .with_compression(Compression::Fastest)
            .with_png_metadata(PngMetadata::new().with_srgb_intent(Some(0)));
        let encoded = encode_rgb8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB).unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.srgb_intent, Some(0));
    }

    // ── High effort on tiny data (brute-force, fork, beam paths) ────

    #[test]
    #[cfg(not(target_arch = "wasm32"))] // recompression uses thread::scope
    #[ignore = "high-effort compression; run with --ignored"]
    fn roundtrip_effort_24_intense_rgba() {
        let (pixels, w, h) = small_rgba_image();
        let img = Img::new(pixels, w, h);
        let config = EncodeConfig::default().with_compression(Compression::Intense);
        let encoded = encode_rgba8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, w as u32);
        assert_eq!(decoded.info.height, h as u32);
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))] // recompression uses thread::scope
    #[ignore = "high-effort compression; run with --ignored"]
    fn roundtrip_effort_27_crush() {
        let (pixels, w, h) = small_rgb_image();
        let img = Img::new(pixels, w, h);
        let config = EncodeConfig::default().with_compression(Compression::Crush);
        let encoded = encode_rgb8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB).unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, w as u32);
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))] // recompression uses thread::scope
    #[ignore = "high-effort compression; run with --ignored"]
    fn roundtrip_effort_30_maniac() {
        let (pixels, w, h) = small_rgb_image();
        let img = Img::new(pixels, w, h);
        let config = EncodeConfig::default().with_compression(Compression::Maniac);
        let encoded = encode_rgb8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB).unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, w as u32);
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))] // recompression uses thread::scope
    #[ignore = "high-effort compression; run with --ignored"]
    fn roundtrip_effort_31_brag() {
        let (pixels, w, h) = small_rgb_image();
        let img = Img::new(pixels, w, h);
        let config = EncodeConfig::default().with_compression(Compression::Brag);
        let encoded = encode_rgb8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB).unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, w as u32);
    }

    // ── 16-bit encode/decode roundtrips with pixel verification ─────

    #[test]
    fn roundtrip_rgb16_pixel_perfect() {
        // Use values where high_byte != low_byte so optimizer won't reduce to 8-bit
        let pixels: Vec<Rgb<u16>> = (0..32)
            .map(|i| Rgb {
                r: i * 2048 + 1, // low byte nonzero → stays 16-bit
                g: i * 1024 + 3,
                b: i * 512 + 7,
            })
            .collect();
        let img = Img::new(pixels.clone(), 8, 4);
        let config = EncodeConfig::default().with_compression(Compression::Balanced);
        let encoded = encode_rgb16(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB).unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, 8);
        assert_eq!(decoded.info.bit_depth, 16);
        let raw = decoded
            .pixels
            .as_view()
            .to_contiguous_bytes()
            .unwrap()
            .into_owned();
        let expected: Vec<u8> = pixels
            .iter()
            .flat_map(|p| [p.r.to_ne_bytes(), p.g.to_ne_bytes(), p.b.to_ne_bytes()].concat())
            .collect();
        assert_eq!(raw, expected);
    }

    #[test]
    fn roundtrip_rgba16_pixel_perfect() {
        let pixels: Vec<Rgba<u16>> = (0..32)
            .map(|i| Rgba {
                r: i * 2048 + 1,
                g: i * 1024 + 3,
                b: i * 512 + 7,
                a: 65535 - i * 1000,
            })
            .collect();
        let img = Img::new(pixels.clone(), 8, 4);
        let config = EncodeConfig::default().with_compression(Compression::Balanced);
        let encoded = encode_rgba16(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, 8);
        assert_eq!(decoded.info.bit_depth, 16);
        assert!(decoded.info.has_alpha);
        let raw = decoded
            .pixels
            .as_view()
            .to_contiguous_bytes()
            .unwrap()
            .into_owned();
        let expected: Vec<u8> = pixels
            .iter()
            .flat_map(|p| {
                [
                    p.r.to_ne_bytes(),
                    p.g.to_ne_bytes(),
                    p.b.to_ne_bytes(),
                    p.a.to_ne_bytes(),
                ]
                .concat()
            })
            .collect();
        assert_eq!(raw, expected);
    }

    #[test]
    fn roundtrip_gray16_pixel_perfect() {
        let pixels: Vec<Gray<u16>> = (0..32).map(|i| Gray(i * 2048 + 1)).collect();
        let img = Img::new(pixels.clone(), 8, 4);
        let config = EncodeConfig::default().with_compression(Compression::Balanced);
        let encoded = encode_gray16(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::GRAY_SRGB)
                .unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, 8);
        assert_eq!(decoded.info.bit_depth, 16);
        assert!(!decoded.info.has_alpha);
        let raw = decoded
            .pixels
            .as_view()
            .to_contiguous_bytes()
            .unwrap()
            .into_owned();
        let expected: Vec<u8> = pixels
            .iter()
            .flat_map(|p| p.value().to_ne_bytes())
            .collect();
        assert_eq!(raw, expected);
    }

    // ── 16-bit values that reduce to 8-bit (optimization path) ──────

    #[test]
    fn rgb16_reduces_to_8bit_when_samples_fit() {
        // Bit-replicated u16 values (`u16 = u8 * 0x0101`) — the strict
        // PNG-lossless 16→8 condition. e.g. value 0x0808 → BE [0x08, 0x08]
        // → reducible to 8-bit 0x08, decoder reconstructs 0x0808 via
        // bit-replication. Values that are mere `u8 << 8` (low byte 0)
        // are rejected by the default `downcast_16_to_8_replicated` flag.
        let pixels: Vec<Rgb<u16>> = (0..32)
            .map(|i| {
                let v = i * 0x0101; // bit-replicated u8 → u16
                Rgb { r: v, g: 0, b: 0 }
            })
            .collect();
        let img = Img::new(pixels, 8, 4);
        let config = EncodeConfig::default().with_compression(Compression::Fastest);
        let encoded = encode_rgb16(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB).unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, 8);
        assert_eq!(decoded.info.bit_depth, 8);
    }

    // ── RGBA fully opaque reduces to RGB ────────────────────────────

    #[test]
    fn rgba8_opaque_reduces_to_rgb() {
        let pixels: Vec<Rgba<u8>> = (0..32)
            .map(|i| Rgba {
                r: (i * 7) as u8,
                g: (i * 13) as u8,
                b: (i * 23) as u8,
                a: 255,
            })
            .collect();
        let img = Img::new(pixels, 8, 4);
        let config = EncodeConfig::default().with_compression(Compression::Fastest);
        let encoded = encode_rgba8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, 8);
        assert!(!decoded.info.has_alpha);
    }

    // ── Grayscale detection ─────────────────────────────────────────

    #[test]
    fn rgb8_grayscale_reduces_to_gray() {
        let pixels: Vec<Rgb<u8>> = (0..32)
            .map(|i| {
                let v = (i * 8) as u8;
                Rgb { r: v, g: v, b: v }
            })
            .collect();
        let img = Img::new(pixels, 8, 4);
        let config = EncodeConfig::default().with_compression(Compression::Fastest);
        let encoded = encode_rgb8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB).unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, 8);
        // Should be decoded as grayscale
        assert!(!decoded.info.has_alpha);
    }

    // ── Small exact palette triggers indexed ─────────────────────────

    #[test]
    fn rgba8_few_colors_uses_indexed() {
        // 4 unique colors → should auto-index
        let pixels: Vec<Rgba<u8>> = (0..64)
            .map(|i| match i % 4 {
                0 => Rgba {
                    r: 255,
                    g: 0,
                    b: 0,
                    a: 255,
                },
                1 => Rgba {
                    r: 0,
                    g: 255,
                    b: 0,
                    a: 255,
                },
                2 => Rgba {
                    r: 0,
                    g: 0,
                    b: 255,
                    a: 255,
                },
                _ => Rgba {
                    r: 0,
                    g: 0,
                    b: 0,
                    a: 255,
                },
            })
            .collect();
        let img = Img::new(pixels, 8, 8);
        let config = EncodeConfig::default().with_compression(Compression::Fastest);
        let encoded = encode_rgba8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, 8);
    }

    // ── High effort on gray8 (low bpp brute-force path) ─────────────

    #[test]
    fn gray8_high_effort_roundtrip() {
        let pixels: Vec<Gray<u8>> = (0..64).map(|i| Gray((i * 4) as u8)).collect();
        let img = Img::new(pixels, 8, 8);
        let config = EncodeConfig::default().with_compression(Compression::High);
        let encoded = encode_gray8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::GRAY_SRGB)
                .unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, 8);
    }

    // ── 16-bit with high effort ─────────────────────────────────────

    #[test]
    fn rgb16_high_effort_roundtrip() {
        let pixels: Vec<Rgb<u16>> = (0..32)
            .map(|i| Rgb {
                r: i * 2048,
                g: i * 1024,
                b: i * 512,
            })
            .collect();
        let img = Img::new(pixels, 8, 4);
        let config = EncodeConfig::default().with_compression(Compression::High);
        let encoded = encode_rgb16(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB).unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, 8);
    }

    // ── Multi-frame APNG roundtrip ──────────────────────────────────

    #[test]
    fn apng_two_frame_roundtrip() {
        let w = 4u32;
        let h = 4u32;
        let sz = (w * h * 4) as usize;
        let frame0: Vec<u8> = (0..sz).map(|i| (i * 3) as u8).collect();
        let frame1: Vec<u8> = (0..sz).map(|i| (i * 7 + 1) as u8).collect();
        let frames = [
            ApngFrameInput::new(
                zenpixels::PixelView::from_bytes(&frame0, w, h, zenpixels::PixelFormat::RGBA8_SRGB)
                    .unwrap(),
                1,
                30,
            ),
            ApngFrameInput::new(
                zenpixels::PixelView::from_bytes(&frame1, w, h, zenpixels::PixelFormat::RGBA8_SRGB)
                    .unwrap(),
                1,
                30,
            ),
        ];
        let config = EncodeConfig::default().with_compression(Compression::Fastest);
        let encoded = config.encode_request().encode_apng(&frames, 0).unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode_apng(encoded.data())
            .unwrap();
        assert_eq!(decoded.frames.len(), 2);
        assert_eq!(decoded.info.width, w);
        assert_eq!(decoded.info.height, h);
        // Verify frame pixel data
        let f0 = decoded.frames[0]
            .pixels
            .as_view()
            .to_contiguous_bytes()
            .unwrap()
            .into_owned();
        let f1 = decoded.frames[1]
            .pixels
            .as_view()
            .to_contiguous_bytes()
            .unwrap()
            .into_owned();
        assert_eq!(f0, frame0);
        assert_eq!(f1, frame1);
    }

    #[test]
    fn apng_high_effort_roundtrip() {
        let w = 4u32;
        let h = 4u32;
        let sz = (w * h * 4) as usize;
        let frame0 = vec![128u8; sz];
        let frame1 = vec![64u8; sz];
        let frames = [
            ApngFrameInput::new(
                zenpixels::PixelView::from_bytes(&frame0, w, h, zenpixels::PixelFormat::RGBA8_SRGB)
                    .unwrap(),
                1,
                10,
            ),
            ApngFrameInput::new(
                zenpixels::PixelView::from_bytes(&frame1, w, h, zenpixels::PixelFormat::RGBA8_SRGB)
                    .unwrap(),
                1,
                10,
            ),
        ];
        let config = EncodeConfig::default().with_compression(Compression::High);
        let encoded = config.encode_request().encode_apng(&frames, 0).unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode_apng(encoded.data())
            .unwrap();
        assert_eq!(decoded.frames.len(), 2);
        let f0 = decoded.frames[0]
            .pixels
            .as_view()
            .to_contiguous_bytes()
            .unwrap()
            .into_owned();
        let f1 = decoded.frames[1]
            .pixels
            .as_view()
            .to_contiguous_bytes()
            .unwrap()
            .into_owned();
        assert_eq!(f0, frame0);
        assert_eq!(f1, frame1);
    }

    // ── Non-animated PNG through decode_apng ────────────────────────

    #[test]
    fn decode_apng_on_static_png() {
        let (pixels, w, h) = small_rgb_image();
        let img = Img::new(pixels, w, h);
        let config = EncodeConfig::default().with_compression(Compression::Fastest);
        let encoded = encode_rgb8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB).unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::unlimited()
            .decode_request()
            .decode_apng(&encoded)
            .unwrap();
        assert_eq!(decoded.frames.len(), 1);
        assert_eq!(decoded.info.width, w as u32);
        assert_eq!(decoded.num_plays, 0);
    }

    #[test]
    fn png3_hdr_cicp_clli_mdcv_16bit_roundtrip() {
        use zencodec::Cicp;
        use zenpixels::hdr::{ContentLightLevel, MasteringDisplay};
        // 4x4 16-bit RGB with HDR-range samples.
        let (w, h) = (4usize, 4usize);
        let pixels: Vec<Rgb<u16>> = (0..(w * h) as u16)
            .map(|i| Rgb {
                r: i.wrapping_mul(4096),
                g: i.wrapping_mul(2048),
                b: 60000u16.wrapping_sub(i.wrapping_mul(3000)),
            })
            .collect();
        let img = Img::new(pixels, w, h);
        let clli = ContentLightLevel::new(1000, 400);
        let config = EncodeConfig::default().with_png_metadata(
            PngMetadata::new()
                .with_cicp(Some(Cicp::BT2100_PQ_RGB))
                .with_content_light_level(Some(clli))
                .with_mastering_display(Some(MasteringDisplay::HDR10_REFERENCE)),
        );
        let encoded = encode_rgb16(
            zenpixels::PixelView::from_imgref(
                img.as_ref(),
                zenpixels::ColorSpace::untagged(3, zenpixels::AlphaMode::None),
            )
            .unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::decode(&encoded).unwrap();
        // 16-bit HDR samples preserved (no downcast).
        assert_eq!(decoded.info.bit_depth, 16);
        // BT.2100 PQ signaling survives in the PNG RGB form.
        assert_eq!(decoded.info.cicp, Some(Cicp::new(9, 16, 0, true)));
        // HDR light-level + mastering-display chunks wired through the public encode API.
        assert_eq!(decoded.info.content_light_level, Some(clli));
        assert!(decoded.info.mastering_display.is_some());
    }

    fn small_rgba() -> Img<Vec<Rgba<u8>>> {
        let pixels: Vec<Rgba<u8>> = (0..16)
            .map(|i| Rgba {
                r: (i * 7) as u8,
                g: (i * 5) as u8,
                b: (i * 3) as u8,
                a: 255,
            })
            .collect();
        Img::new(pixels, 4, 4)
    }

    fn unknown(tag: &[u8; 4], data: &[u8], position: AncillaryPosition) -> OwnedAncillaryChunk {
        OwnedAncillaryChunk {
            tag: *tag,
            data: data.to_vec(),
            position,
        }
    }

    #[test]
    fn unknown_chunks_written_both_sides_of_idat() {
        let config = EncodeConfig::default()
            .with_compression(Compression::Fastest)
            .with_downcast(DowncastFlags::none())
            .with_png_metadata(PngMetadata::new().with_unknown_chunks(vec![
                unknown(b"vpAg", b"pre-payload", AncillaryPosition::BeforeIdat),
                unknown(b"prVa", b"post-payload", AncillaryPosition::AfterIdat),
            ]));
        let encoded = encode_rgba8(
            zenpixels::PixelView::from_imgref(
                small_rgba().as_ref(),
                zenpixels::ColorSpace::SRGB_ALPHA,
            )
            .unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let chunks: Vec<_> = crate::ancillary_chunks(&encoded, true)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let pre = chunks.iter().find(|c| &c.tag == b"vpAg").unwrap();
        assert_eq!(pre.data, b"pre-payload");
        assert_eq!(pre.position, AncillaryPosition::BeforeIdat);
        let post = chunks.iter().find(|c| &c.tag == b"prVa").unwrap();
        assert_eq!(post.data, b"post-payload");
        assert_eq!(post.position, AncillaryPosition::AfterIdat);
    }

    #[test]
    fn unknown_chunks_reject_critical_and_invalid_names() {
        let img = small_rgba();
        for (tag, name) in [
            (*b"IDAT", "critical"),
            (*b"VpAg", "uppercase first"),
            (*b"vpag", "lowercase third"),
            (*b"v1Ag", "non-letter"),
        ] {
            let config = EncodeConfig::default().with_png_metadata(
                PngMetadata::new().with_unknown_chunks(vec![unknown(
                    &tag,
                    b"x",
                    AncillaryPosition::BeforeIdat,
                )]),
            );
            let err = encode_rgba8(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                    .unwrap(),
                None,
                &config,
                None,
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("not an ancillary PNG chunk name")
                    || err.to_string().contains("duplicate"),
                "{name}: unexpected error {err}"
            );
        }
    }

    #[test]
    fn unknown_chunks_reject_emitted_tags() {
        let config = EncodeConfig::default().with_png_metadata(
            PngMetadata::new().with_unknown_chunks(vec![unknown(
                b"tRNS",
                b"x",
                AncillaryPosition::BeforeIdat,
            )]),
        );
        let err = encode_rgba8(
            zenpixels::PixelView::from_imgref(
                small_rgba().as_ref(),
                zenpixels::ColorSpace::SRGB_ALPHA,
            )
            .unwrap(),
            None,
            &config,
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("duplicate"), "{err}");
    }

    #[test]
    fn unknown_chunks_streaming_path_emits_tail() {
        // Effort 0 with a declared canvas takes the incremental
        // true-streaming path; its AfterIdat chunks must still land
        // between IDAT and IEND.
        use zencodec::encode::{EncodeDeclaration, EncodeJob, EncoderConfig, RowEncoder};
        use zenpixels::{PixelFormat, PixelView};
        let mut rows = crate::PngEncoderConfig::new()
            .with_compression(Compression::None)
            .with_downcast(DowncastFlags::none())
            .with_png_metadata(PngMetadata::new().with_unknown_chunks(vec![unknown(
                b"prVa",
                b"streamed",
                AncillaryPosition::AfterIdat,
            )]))
            .job()
            .row_encoder(&EncodeDeclaration::new(4, 4, PixelFormat::RGBA8_SRGB))
            .unwrap();
        let pixels = [7u8; 4 * 4 * 4];
        for row in pixels.as_chunks::<16>().0 {
            rows.push_rows(PixelView::new(row, 4, 1, 16, &zenpixels::formats::RGBA8_SRGB).unwrap())
                .unwrap();
        }
        let out = rows.finish().unwrap();
        let chunks: Vec<_> = crate::ancillary_chunks(out.data(), true)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let post = chunks.iter().find(|c| &c.tag == b"prVa").unwrap();
        assert_eq!(post.data, b"streamed");
        assert_eq!(post.position, AncillaryPosition::AfterIdat);
    }

    #[test]
    fn decode_reports_only_uninterpreted_unknowns_with_positions() {
        let config = EncodeConfig::default()
            .with_compression(Compression::Fastest)
            .with_downcast(DowncastFlags::none())
            .with_png_metadata(PngMetadata::new().with_unknown_chunks(vec![
                unknown(b"vpAg", b"pre", AncillaryPosition::BeforeIdat),
                unknown(b"prVa", b"post", AncillaryPosition::AfterIdat),
            ]));
        let encoded = encode_rgba8(
            zenpixels::PixelView::from_imgref(
                small_rgba().as_ref(),
                zenpixels::ColorSpace::SRGB_ALPHA,
            )
            .unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decode_config = crate::PngDecoderConfig::default().with_collect_unknown_chunks(true);
        let decoded = decode_config.decode_request().decode(&encoded).unwrap();
        // Opt-in collection reports both supplied chunks verbatim with their
        // declared side — the same records the decoder skipped while walking
        // the file once. Off by default (no decode-time payload copies).
        assert!(
            crate::decode(&encoded)
                .unwrap()
                .info
                .unknown_chunks
                .is_empty()
        );
        assert_eq!(decoded.info.unknown_chunks.len(), 2);
        assert_eq!(&decoded.info.unknown_chunks[0].tag, b"vpAg");
        assert_eq!(decoded.info.unknown_chunks[0].data, b"pre");
        assert_eq!(
            decoded.info.unknown_chunks[0].position,
            AncillaryPosition::BeforeIdat
        );
        assert_eq!(&decoded.info.unknown_chunks[1].tag, b"prVa");
        assert_eq!(decoded.info.unknown_chunks[1].data, b"post");
        assert_eq!(
            decoded.info.unknown_chunks[1].position,
            AncillaryPosition::AfterIdat
        );
        // Feeding them back verbatim round-trips the unknown metadata.
        let reconfig = EncodeConfig::default()
            .with_compression(Compression::Fastest)
            .with_downcast(DowncastFlags::none())
            .with_png_metadata(
                PngMetadata::new().with_unknown_chunks(decoded.info.unknown_chunks.clone()),
            );
        let reencoded = encode_rgba8(
            zenpixels::PixelView::from_imgref(
                small_rgba().as_ref(),
                zenpixels::ColorSpace::SRGB_ALPHA,
            )
            .unwrap(),
            None,
            &reconfig,
            None,
        )
        .unwrap();
        let redecoded = decode_config.decode_request().decode(&reencoded).unwrap();
        assert_eq!(redecoded.info.unknown_chunks, decoded.info.unknown_chunks);
    }
}
