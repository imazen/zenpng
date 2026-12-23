//! zencodec trait implementations for PNG.
//!
//! Provides [`PngEncoderConfig`] and [`PngDecoderConfig`] types that implement the
//! [`EncoderConfig`] / [`DecoderConfig`] traits from zencodec.
#![allow(dead_code)]

extern crate std;

#[cfg(feature = "controlled-decode")]
mod controlled;
mod declaration;
mod operating;
pub use operating::PngCustomParams;

use alloc::borrow::Cow;
use alloc::vec::Vec;

use whereat::{At, at};
use zencodec::decode::{AnimationFrame, DecodeCapabilities, DecodeOutput, OutputInfo};
use zencodec::encode::{
    DecodeComplexity, DecodeComplexityError, DecodeComplexityOption, Effort, EffortError,
    EffortSupport, EncodeCapabilities, EncodeDeclaration, EncodeOutput, EncodeParams,
    EncodeParamsError, Fidelity, FidelityTargetError, OperatingPoint,
};
use zencodec::estimate::ImageCharacteristics;
use zencodec::{CodecError, ImageFormat, ImageInfo, Metadata, ResourceLimits};
use zenpixels::{
    AlphaMode, Cicp, ColorSpace, HlgMode, PixelFormat, PixelView, PixelViewMut, Primaries,
    SampleLayout, SignalRange, Transfer,
};

use crate::decode::PngDecodeConfig;
use crate::encode::{DowncastFlags, EncodeConfig};
use crate::error::PngError;

// ── Supported descriptors ────────────────────────────────────────────

// HDR / wide-gamut forms. PNG 3rd ed. signals colour with the `cICP` chunk, so
// these need no new pixel machinery -- 16-bit RGB samples plus four bytes of
// code points. Leaving them off the lists did not make them fail cleanly: the
// encode negotiator (`adapt_for_encode_cow`) is documented as *permissive*, so
// a PQ buffer whose primaries happened to match an entry was passed through
// UNCONVERTED and written with no cICP -- PQ pixels in a file that claims sRGB,
// silently, unless the caller thought to pass `with_cicp` by hand. A buffer
// whose primaries did *not* match (Display-P3) instead attempted a real gamut
// conversion and failed for want of a peak luminance. Advertising these makes
// the match exact in both cases: nothing is converted, nothing is mislabelled.

const fn rgb_spec(
    layout: SampleLayout,
    primaries: Primaries,
    transfer: Transfer,
    alpha: AlphaMode,
) -> PixelFormat {
    PixelFormat::new_const(
        layout,
        ColorSpace::rgb(primaries, transfer, SignalRange::Full, alpha, None),
    )
}

const RGB16_P3_PQ: PixelFormat = rgb_spec(
    SampleLayout::RGB16,
    Primaries::DisplayP3,
    Transfer::Pq,
    AlphaMode::None,
);
const RGB16_P3_HLG: PixelFormat = rgb_spec(
    SampleLayout::RGB16,
    Primaries::DisplayP3,
    Transfer::Hlg(HlgMode::Scene),
    AlphaMode::None,
);
const RGBA16_BT2100_PQ: PixelFormat = rgb_spec(
    SampleLayout::RGBA16,
    Primaries::Bt2020,
    Transfer::Pq,
    AlphaMode::Straight,
);
const RGBA16_BT2100_HLG: PixelFormat = rgb_spec(
    SampleLayout::RGBA16,
    Primaries::Bt2020,
    Transfer::Hlg(HlgMode::Scene),
    AlphaMode::Straight,
);
const RGBA16_P3_PQ: PixelFormat = rgb_spec(
    SampleLayout::RGBA16,
    Primaries::DisplayP3,
    Transfer::Pq,
    AlphaMode::Straight,
);
const RGBA16_P3_HLG: PixelFormat = rgb_spec(
    SampleLayout::RGBA16,
    Primaries::DisplayP3,
    Transfer::Hlg(HlgMode::Scene),
    AlphaMode::Straight,
);

static ENCODE_DESCRIPTORS: &[PixelFormat] = &[
    PixelFormat::GRAYA8_SRGB,
    crate::pixel::default_spec(SampleLayout::GRAYA16),
    PixelFormat::RGB8_SRGB,
    PixelFormat::RGBA8_SRGB,
    PixelFormat::GRAY8_SRGB,
    PixelFormat::BGRA8_SRGB,
    PixelFormat::RGBX8_SRGB,
    PixelFormat::BGRX8_SRGB,
    PixelFormat::RGB16_SRGB,
    PixelFormat::RGBA16_SRGB,
    PixelFormat::GRAY16_SRGB,
    PixelFormat::RGBF32_LINEAR,
    PixelFormat::RGBAF32_LINEAR,
    PixelFormat::GRAYF32_LINEAR,
    PixelFormat::RGB16_BT2100_PQ,
    PixelFormat::RGB16_BT2100_HLG_SCENE,
    RGB16_P3_PQ,
    RGB16_P3_HLG,
    RGBA16_BT2100_PQ,
    RGBA16_BT2100_HLG,
    RGBA16_P3_PQ,
    RGBA16_P3_HLG,
    PixelFormat::RGB8_DISPLAY_P3,
    PixelFormat::RGBA8_DISPLAY_P3,
];

static DECODE_DESCRIPTORS: &[PixelFormat] = &[
    PixelFormat::RGB8_SRGB,
    PixelFormat::RGBA8_SRGB,
    PixelFormat::GRAY8_SRGB,
    PixelFormat::BGRA8_SRGB,
    PixelFormat::RGB16_SRGB,
    PixelFormat::RGBA16_SRGB,
    PixelFormat::GRAY16_SRGB,
    PixelFormat::RGBF32_LINEAR,
    PixelFormat::RGBAF32_LINEAR,
    PixelFormat::GRAYF32_LINEAR,
    PixelFormat::RGB16_BT2100_PQ,
    PixelFormat::RGB16_BT2100_HLG_SCENE,
    RGB16_P3_PQ,
    RGB16_P3_HLG,
    RGBA16_BT2100_PQ,
    RGBA16_BT2100_HLG,
    RGBA16_P3_PQ,
    RGBA16_P3_HLG,
    PixelFormat::RGB8_DISPLAY_P3,
    PixelFormat::RGBA8_DISPLAY_P3,
];

// ── PngEncoderConfig ─────────────────────────────────────────────────

/// PNG encoder configuration implementing [`EncoderConfig`](zencodec::encode::EncoderConfig).
///
/// Use [`with_compression`](PngEncoderConfig::with_compression) to control compression level.
/// When the `quantize` feature is enabled, setting quality < 100 enables
/// auto-indexed encoding via [`encode_auto`](crate::encode_auto),
/// which quantizes RGBA8 images to ≤256 colors when quality is acceptable.
///
/// Shared [`EncodeParams`] can combine a PNG [`Effort`] with
/// [`DecodeComplexity`] and [`PngCustomParams`]. The fastest decode tier
/// uses filter None and stored DEFLATE. Normal and Unconstrained share PNG's
/// compressed path. Explicit [`Fidelity::Lossless`] preserves native sample
/// values, including RGB behind zero alpha, and requires integer input.
#[derive(Clone, Debug)]
pub struct PngEncoderConfig {
    config: EncodeConfig,
    operating: operating::OperatingParams,
    effort: Option<i32>,
    quality: Option<f32>,
    lossless: bool,
    /// From `EncoderConfig::with_prefer_streaming`.
    prefer_streaming: Option<bool>,
    /// `with_downcast` was called: the streaming preference leaves it alone.
    downcast_set: bool,
}

impl PngEncoderConfig {
    /// Create a default PNG encoder config.
    #[must_use]
    pub fn new() -> Self {
        Self {
            config: EncodeConfig::default(),
            operating: operating::OperatingParams::default(),
            effort: None,
            quality: None,
            lossless: true,
            prefer_streaming: None,
            downcast_set: false,
        }
    }

    /// Set PNG compression level directly.
    #[must_use]
    pub fn with_compression(mut self, compression: crate::Compression) -> Self {
        self.config.compression = compression;
        self.operating.set_native_compression();
        self
    }

    /// Set PNG row filter strategy directly.
    #[must_use]
    pub fn with_filter(mut self, filter: crate::Filter) -> Self {
        self.config.filter = filter;
        self
    }

    /// Set the CICP color signal written to the PNG `cICP` chunk.
    ///
    /// Emitted directly (cICP-only) — this is the builder-level carrier that
    /// `encode_raw` reads via `config.cicp`, the same path the `encode_*`
    /// convenience methods use. It does **not** route through the color-emit
    /// resolver (which may synthesize an ICC), so it lets the trait
    /// [`Encoder::encode`](zencodec::encode::Encoder::encode) consume a
    /// PixelBuf/`PixelView` directly while emitting cICP without an ICC —
    /// the right shape for HDR (`RGB16_BT2100_PQ`/HLG) renditions where the
    /// cICP chunk is the canonical signal. For resolver-driven emission
    /// (cICP + synthesized ICC), pass a [`Metadata`] via the job instead.
    #[must_use]
    pub fn with_cicp(mut self, cicp: Option<zencodec::Cicp>) -> Self {
        self.config = self.config.with_cicp(cicp);
        self
    }

    /// Set the content light level written to the PNG `cLLI` chunk.
    /// This carrier does not require a cICP chunk.
    #[must_use]
    pub fn with_content_light_level(
        mut self,
        clli: Option<zenpixels::hdr::ContentLightLevel>,
    ) -> Self {
        self.config = self.config.with_content_light_level(clli);
        self
    }

    /// Set exact PNG `cLLI` values in 0.0001 cd/m² units.
    /// Overrides the whole-nit metadata view; zero means unknown.
    #[must_use]
    pub fn with_content_light_level_raw(mut self, clli: Option<[u32; 2]>) -> Self {
        self.config = self.config.with_content_light_level_raw(clli);
        self
    }

    /// Set exact PNG `mDCV` bytes, overriding the floating-point metadata view.
    /// The payload is emitted only alongside cICP, as required by PNG.
    #[must_use]
    pub fn with_mastering_display_raw(mut self, mdcv: Option<[u8; 24]>) -> Self {
        self.config = self.config.with_mastering_display_raw(mdcv);
        self
    }

    /// Preserve RGB samples under zero alpha in still, row and truecolor APNG output.
    /// Explicit quantization/conversion settings remain independent.
    #[must_use]
    pub fn with_preserve_transparent_rgb(mut self, preserve: bool) -> Self {
        self.config = self.config.with_preserve_transparent_rgb(preserve);
        self.operating.preserve_pinned = true;
        self
    }

    /// Set near-lossless bit rounding (0-4).
    ///
    /// Rounds least-significant bits of each 8-bit sample to improve
    /// compression without palette quantization.
    #[must_use]
    pub fn with_near_lossless_bits(mut self, bits: u8) -> Self {
        self.config.near_lossless_bits = bits;
        self
    }

    /// Replace the downcast flag set (see [`DowncastFlags`]). Default:
    /// every lossless downcast on (opaque RGBA → RGB, gray detection,
    /// palette when it fits, …), which needs the whole image before
    /// compressing. With [`DowncastFlags::none()`], `push_rows` at efforts
    /// 1-15 with a canvas size compresses strip by strip as rows arrive
    /// instead of buffering the image (output byte-identical to a
    /// multi-threaded one-shot encode).
    #[must_use]
    pub fn with_downcast(mut self, flags: DowncastFlags) -> Self {
        self.config.downcast = flags;
        self.downcast_set = true;
        self
    }

    /// Select sequential or automatic parallel encoding. The default is
    /// [`ThreadingPolicy::Parallel`](zencodec::ThreadingPolicy::Parallel).
    /// A sequential job limit takes precedence over this setting.
    /// [`with_max_threads`](Self::with_max_threads) caps automatic parallelism.
    #[must_use]
    pub fn with_threading(mut self, policy: zencodec::ThreadingPolicy) -> Self {
        self.config.parallel = policy.is_parallel();
        self
    }

    /// Cap native encoder workers. `0` (the default) uses available cores;
    /// `1` forces sequential encoding regardless of the threading policy.
    /// The cap is retained when a job requests automatic parallelism.
    #[must_use]
    pub fn with_max_threads(mut self, max_threads: usize) -> Self {
        self.config.max_threads = max_threads;
        self
    }

    /// Supply ancillary chunks emitted verbatim around the image data,
    /// including on the `push_rows` streaming paths.
    /// See [`EncodeConfig::unknown_chunks`] for naming and ownership rules.
    #[must_use]
    pub fn with_unknown_chunks(mut self, chunks: Vec<crate::OwnedAncillaryChunk>) -> Self {
        self.config.unknown_chunks = chunks;
        self
    }

    /// Set a soft per-image time budget (in milliseconds) that raises low
    /// efforts on small images when higher effort still fits within the budget.
    ///
    /// Default is `0` (disabled). See [`EncodeConfig::with_min_effort_time_budget_ms`].
    #[must_use]
    pub fn with_min_effort_time_budget_ms(mut self, budget_ms: u32) -> Self {
        self.config = self.config.with_min_effort_time_budget_ms(budget_ms);
        self
    }

    /// Current small-image effort-floor time budget in milliseconds (`0` = disabled).
    #[must_use]
    pub fn min_effort_time_budget_ms(&self) -> u32 {
        self.config.min_effort_time_budget_ms()
    }

    /// Maximum pixel count (`width * height`) at which row-streaming encodes at
    /// effort 0 or 1 buffer the image so lossless downcasts can run.
    ///
    /// Default is `0` (effort 0 stays true-streaming; effort 1 automatically
    /// buffers up to 256×256 when downcasts are enabled).
    /// See [`EncodeConfig::with_small_image_buffer_pixels`].
    #[must_use]
    pub fn with_small_image_buffer_pixels(mut self, max_pixels: u64) -> Self {
        self.config = self.config.with_small_image_buffer_pixels(max_pixels);
        self
    }

    /// Current small-image row-buffering threshold in pixels (`0` = default).
    #[must_use]
    pub fn small_image_buffer_pixels(&self) -> u64 {
        self.config.small_image_buffer_pixels()
    }

    /// Convenience: encode RGB8 pixels in one call.
    pub fn encode_rgb8(&self, img: PixelView<'_>) -> Result<EncodeOutput, At<PngError>> {
        use zencodec::encode::EncoderConfig;
        crate::pixel::require_layout(img.format(), SampleLayout::RGB8)?;
        self.clone().job().into_png_encoder().encode_inner(img)
    }

    /// Convenience: encode RGBA8 pixels in one call.
    pub fn encode_rgba8(&self, img: PixelView<'_>) -> Result<EncodeOutput, At<PngError>> {
        use zencodec::encode::EncoderConfig;
        crate::pixel::require_layout(img.format(), SampleLayout::RGBA8)?;
        self.clone().job().into_png_encoder().encode_inner(img)
    }

    /// Convenience: encode Gray8 pixels in one call.
    pub fn encode_gray8(&self, img: PixelView<'_>) -> Result<EncodeOutput, At<PngError>> {
        use zencodec::encode::EncoderConfig;
        crate::pixel::require_layout(img.format(), SampleLayout::GRAY8)?;
        self.clone().job().into_png_encoder().encode_inner(img)
    }

    /// Convenience: encode RGB16 pixels in one call.
    pub fn encode_rgb16(&self, img: PixelView<'_>) -> Result<EncodeOutput, At<PngError>> {
        use zencodec::encode::EncoderConfig;
        crate::pixel::require_layout(img.format(), SampleLayout::RGB16)?;
        self.clone().job().into_png_encoder().encode_inner(img)
    }

    /// Convenience: encode RGBA16 pixels in one call.
    pub fn encode_rgba16(&self, img: PixelView<'_>) -> Result<EncodeOutput, At<PngError>> {
        use zencodec::encode::EncoderConfig;
        crate::pixel::require_layout(img.format(), SampleLayout::RGBA16)?;
        self.clone().job().into_png_encoder().encode_inner(img)
    }

    /// Convenience: encode Gray16 pixels in one call.
    pub fn encode_gray16(&self, img: PixelView<'_>) -> Result<EncodeOutput, At<PngError>> {
        use zencodec::encode::EncoderConfig;
        crate::pixel::require_layout(img.format(), SampleLayout::GRAY16)?;
        self.clone().job().into_png_encoder().encode_inner(img)
    }

    /// Convenience: encode RGB F32 pixels in one call.
    pub fn encode_rgb_f32(&self, img: PixelView<'_>) -> Result<EncodeOutput, At<PngError>> {
        use zencodec::encode::EncoderConfig;
        crate::pixel::require_layout(img.format(), SampleLayout::RGBF32)?;
        self.clone().job().into_png_encoder().encode_inner(img)
    }

    /// Convenience: encode RGBA F32 pixels in one call.
    pub fn encode_rgba_f32(&self, img: PixelView<'_>) -> Result<EncodeOutput, At<PngError>> {
        use zencodec::encode::EncoderConfig;
        crate::pixel::require_layout(img.format(), SampleLayout::RGBAF32)?;
        self.clone().job().into_png_encoder().encode_inner(img)
    }

    /// Convenience: encode Gray F32 pixels in one call.
    pub fn encode_gray_f32(&self, img: PixelView<'_>) -> Result<EncodeOutput, At<PngError>> {
        use zencodec::encode::EncoderConfig;
        crate::pixel::require_layout(img.format(), SampleLayout::GRAYF32)?;
        self.clone().job().into_png_encoder().encode_inner(img)
    }

    /// Convenience: encode BGRA8 pixels (swizzles to RGBA) in one call.
    pub fn encode_bgra8(&self, img: PixelView<'_>) -> Result<EncodeOutput, At<PngError>> {
        use zencodec::encode::EncoderConfig;
        crate::pixel::require_layout(img.format(), SampleLayout::BGRA8)?;
        self.clone().job().into_png_encoder().encode_inner(img)
    }
}

impl Default for PngEncoderConfig {
    fn default() -> Self {
        Self::new()
    }
}

fn effort_to_compression(effort: i32) -> crate::Compression {
    use crate::Compression;
    match effort {
        ..=0 => Compression::None,
        1 => Compression::Fastest,
        2 => Compression::Turbo,
        3 => Compression::Fast,
        4 => Compression::Balanced,
        5 => Compression::Thorough,
        6 => Compression::High,
        7 => Compression::Aggressive,
        8 => Compression::Intense,
        9 => Compression::Crush,
        10 => Compression::Maniac,
        11 => Compression::Brag,
        _ => Compression::Minutes,
    }
}

/// Convert generic quality (0–100) to MPE threshold.
///
/// Piecewise-linear interpolation calibrated so that `quality=Q` produces
/// the same SSIMULACRA2 score as libjpeg-turbo at quality Q, via the chain:
///
///   quality → MPE threshold → (zenquant quantization) → MPE → SSIM2
///
/// Derived from 27,170 libjpeg-turbo measurements across 209 CID22-512
/// images (SSIM2 anchor), plus zenquant's 1992-image MPE↔SSIM2 calibration.
///
/// | quality | libjpeg SSIM2 | MPE    |
/// |---------|---------------|--------|
/// | 100     | lossless      | 0.000  |
/// | 99      | 95.9          | 0.003  |
/// | 95      | 91.5          | 0.007  |
/// | 90      | 87.7          | 0.011  |
/// | 85      | 84.3          | 0.015  |
/// | 80      | 81.2          | 0.020  |
/// | 75      | 78.3          | 0.026  |
/// | 70      | 75.3          | 0.031  |
/// | 60      | 72.0          | 0.037  |
/// | 50      | 68.4          | 0.044  |
/// | 40      | 63.9          | 0.052  |
/// | 30      | 59.2          | 0.060  |
/// | 0       | —             | 0.100  |
fn quality_to_mpe(quality: f32) -> f32 {
    // (quality, mpe) — sorted descending by quality.
    // Calibrated to match libjpeg-turbo SSIMULACRA2 at each quality level.
    const TABLE: [(f32, f32); 14] = [
        (100.0, 0.000),
        (99.0, 0.003),
        (95.0, 0.007),
        (90.0, 0.011),
        (85.0, 0.015),
        (80.0, 0.020),
        (75.0, 0.026),
        (70.0, 0.031),
        (60.0, 0.037),
        (50.0, 0.044),
        (40.0, 0.052),
        (30.0, 0.060),
        (10.0, 0.085),
        (0.0, 0.100),
    ];

    let quality = quality.clamp(0.0, 100.0);

    // Exact endpoint matches
    if quality >= TABLE[0].0 {
        return TABLE[0].1;
    }
    let last = TABLE.len() - 1;
    if quality <= TABLE[last].0 {
        return TABLE[last].1;
    }

    // Find the bracketing interval (table is sorted descending by quality)
    for i in 0..last {
        let (q_hi, mpe_hi) = TABLE[i];
        let (q_lo, mpe_lo) = TABLE[i + 1];
        if quality >= q_lo {
            let t = (q_hi - quality) / (q_hi - q_lo);
            return mpe_hi + t * (mpe_lo - mpe_hi);
        }
    }
    TABLE[last].1
}

/// Inverse of [`quality_to_mpe`]'s SSIM2 calibration: map a target SSIMULACRA2
/// score to the zenpng quality dial that achieves it (per the libjpeg-turbo
/// anchor table above). zenpng has no native SSIM2 loop, so a [`Fidelity`]
/// SSIM2 target maps through this in a single pass and
/// `resolved_target_fidelity` reports the resulting `codec_quality`.
fn ssim2_to_quality(score: f32) -> f32 {
    // (ssim2, quality) — the SSIM2 column of `quality_to_mpe`'s table, inverted
    // and sorted ascending by SSIM2.
    const TABLE: [(f32, f32); 11] = [
        (59.2, 30.0),
        (63.9, 40.0),
        (68.4, 50.0),
        (72.0, 60.0),
        (75.3, 70.0),
        (78.3, 75.0),
        (81.2, 80.0),
        (84.3, 85.0),
        (87.7, 90.0),
        (91.5, 95.0),
        (95.9, 99.0),
    ];
    if score <= TABLE[0].0 {
        return TABLE[0].1;
    }
    let last = TABLE.len() - 1;
    if score >= TABLE[last].0 {
        return 100.0;
    }
    for i in 0..last {
        let (s_lo, q_lo) = TABLE[i];
        let (s_hi, q_hi) = TABLE[i + 1];
        if score <= s_hi {
            let t = (score - s_lo) / (s_hi - s_lo);
            return q_lo + t * (q_hi - q_lo);
        }
    }
    100.0
}

/// Coarse, uncalibrated map from a butteraugli max-norm distance (lower is
/// better) to the zenpng quality dial. zenpng has no native butteraugli model
/// (its lossy path is palette quantization), so this exists only so a
/// butteraugli [`Fidelity`] target is honored rather than dropped;
/// `resolved_target_fidelity` reports the resulting `codec_quality`.
fn butteraugli_to_quality(distance: f32) -> f32 {
    // d≈0.5 (near-visually-lossless) → ~q95; +1.0 distance ≈ −10 quality.
    (95.0 - (distance - 0.5) * 10.0).clamp(30.0, 100.0)
}

/// Thread budget for `iDOT` parallel decode under a zencodec threading policy.
fn decode_threads(policy: zencodec::ThreadingPolicy) -> usize {
    if policy.is_parallel() { 0 } else { 1 }
}

/// Apply threading policy to PNG encode config fields.
fn apply_threading(config: &mut crate::encode::EncodeConfig, policy: zencodec::ThreadingPolicy) {
    if !policy.is_parallel() {
        config.max_threads = 1;
        config.parallel = false;
    }
}

static PNG_ENCODE_CAPS: EncodeCapabilities = EncodeCapabilities::new()
    .with_icc(true)
    .with_exif(true)
    .with_xmp(true)
    .with_cicp(true)
    // PNG `cICP` is a standardized, real-world-honored CICP carrier (valid
    // carrier), but it is NOT safe as the *sole* color carrier — decoder
    // support is still uneven, so an ICC must stay alongside it. Without these
    // flags `resolve_color_emit` would treat PNG's cICP as invalid and drop it.
    .with_cicp_is_valid_carrier(true)
    .with_cicp_safe_sole_carrier(false)
    .with_stop(true)
    .with_animation(true)
    .with_animation_timing(true)
    .with_lossless(true)
    .with_lossy(true)
    .with_native_gray(true)
    .with_native_16bit(true)
    .with_native_f32(true)
    .with_native_alpha(true)
    .with_push_rows(true)
    // Effort 0 and the strip efforts on large enough images; see `begin`.
    .with_streaming_output(true)
    .with_enforces_max_pixels(true)
    .with_enforces_max_memory(true)
    .with_effort_range(0, 12)
    .with_quality_range(0.0, 100.0)
    .with_threads_supported_range(1, 16);

impl PngEncoderConfig {
    /// Set the generic lossy quality target (`0.0..=100.0`).
    ///
    /// Values `< 100.0` implicitly disable lossless mode (enabling auto-indexed
    /// lossy encoding when a quantizer feature is enabled).
    pub fn with_generic_quality(mut self, quality: f32) -> Self {
        self.operating.clear_fidelity();
        self.quality = Some(quality);
        if quality < 100.0 {
            self.lossless = false;
        }
        self
    }

    /// Configured generic lossy quality target, if set.
    pub fn generic_quality(&self) -> Option<f32> {
        self.quality
    }

    /// Enable or disable lossless mode.
    ///
    /// Lossless is PNG's native mode and the default. One caveat applies even
    /// here: for 8-bit RGBA output at effort > 0, the RGB bytes under
    /// `alpha == 0` are zeroed for compression (visible pixels are exact; see
    /// [`encode_rgba8`](crate::encode_rgba8) for details).
    pub fn with_lossless(mut self, lossless: bool) -> Self {
        self.operating.clear_fidelity();
        self.lossless = lossless;
        self
    }

    /// Whether lossless mode is enabled.
    pub fn is_lossless(&self) -> Option<bool> {
        Some(self.lossless)
    }
}

impl zencodec::encode::EncoderConfig for PngEncoderConfig {
    type Error = At<CodecError>;
    type Job = PngEncodeJob;

    /// `true`: no whole-image downcasts (unless `with_downcast` chose them),
    /// so efforts 1-15 stream in ~512 KiB strips and effort 0 row by row.
    /// The cost is the reductions the downcasts would have found (dropping a
    /// dead alpha channel, gray, palette). Efforts above 15 still search the
    /// whole image and report `AT_FINISH`.
    fn with_prefer_streaming(mut self, prefer: bool) -> Self {
        self.prefer_streaming = Some(prefer);
        if !self.downcast_set {
            self.config.downcast = if prefer {
                DowncastFlags::none()
            } else {
                DowncastFlags::default()
            };
        }
        self
    }

    fn prefers_streaming(&self) -> Option<bool> {
        Some(self.prefer_streaming.unwrap_or(false))
    }

    fn format() -> ImageFormat {
        ImageFormat::Png
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        ENCODE_DESCRIPTORS
    }

    fn capabilities() -> &'static EncodeCapabilities {
        &PNG_ENCODE_CAPS
    }

    fn with_generic_effort(mut self, effort: i32) -> Self {
        self.effort = Some(effort);
        self.operating.set_native_compression();
        self.operating.compression_pinned = false;
        self.config.compression = effort_to_compression(effort);
        self
    }

    fn generic_effort(&self) -> Option<i32> {
        self.effort
    }

    fn try_with_effort(self, effort: Effort) -> Result<Self, EffortError> {
        self.checked_effort(effort)
    }

    fn effort(&self) -> Option<Effort> {
        self.operating.effort
    }

    fn supported_efforts(&self) -> EffortSupport {
        self.effort_support()
    }

    fn try_with_decode_complexity(
        self,
        tier: DecodeComplexity,
    ) -> Result<Self, DecodeComplexityError> {
        self.checked_complexity(tier)
    }

    fn decode_complexity(&self) -> Option<DecodeComplexity> {
        self.operating.complexity
    }

    fn supported_decode_complexities(&self) -> Cow<'static, [DecodeComplexityOption]> {
        self.complexity_options()
    }

    fn try_with_fidelity(self, target: Fidelity) -> Result<Self, FidelityTargetError> {
        self.checked_fidelity(target)
    }

    fn try_with_params(self, params: &EncodeParams) -> Result<Self, EncodeParamsError> {
        self.apply_params(params)
    }

    fn try_resolve_operating_point(
        &self,
        image: &ImageCharacteristics,
    ) -> Result<OperatingPoint, EncodeParamsError> {
        self.operating_point(image)
    }

    fn try_resolve_operating_point_with(
        &self,
        params: &EncodeParams,
        image: &ImageCharacteristics,
    ) -> Result<OperatingPoint, EncodeParamsError> {
        self.clone().apply_params(params)?.operating_point(image)
    }

    /// Honor a [`Fidelity`](zencodec::encode::Fidelity) target as natively as
    /// PNG allows.
    ///
    /// - `Lossless` → PNG's native lossless mode (the default).
    /// - `Lossy(CodecSpecificQuality(q))` → the lossy palette quality dial.
    /// - `Lossy(ApproxSsim2(s))` → mapped onto the quality dial via the
    ///   inverse SSIM2 calibration (`ssim2_to_quality`).
    /// - `Lossy(ApproxButteraugli(d))` → coarse-mapped via
    ///   `butteraugli_to_quality` (no native PNG butteraugli model).
    ///
    /// The lossy path is palette quantization (feature-gated); with no
    /// quantizer the quality is inert but the resolved report stays consistent.
    /// `resolved_target_fidelity` reports a lossy target as `codec_quality`,
    /// honest that no metric convergence happened.
    fn with_fidelity(self, fidelity: zencodec::encode::Fidelity) -> Self {
        use zencodec::encode::{Fidelity, LossyTarget};
        match fidelity {
            Fidelity::Lossless => self.checked_fidelity(fidelity).expect("lossless PNG"),
            Fidelity::Lossy(LossyTarget::CodecSpecificQuality(q)) => {
                self.with_lossless(false).with_generic_quality(q)
            }
            Fidelity::Lossy(LossyTarget::ApproxSsim2(s)) => self
                .with_lossless(false)
                .with_generic_quality(ssim2_to_quality(s)),
            Fidelity::Lossy(LossyTarget::ApproxButteraugli(d)) => self
                .with_lossless(false)
                .with_generic_quality(butteraugli_to_quality(d)),
            // `Fidelity` / `LossyTarget` are `#[non_exhaustive]`.
            _ => self.with_lossless(false).with_generic_quality(85.0),
        }
    }

    fn resolved_target_fidelity(&self) -> Option<zencodec::encode::Fidelity> {
        use zencodec::encode::Fidelity;
        if self.lossless {
            return Some(Fidelity::Lossless);
        }
        self.quality.map(Fidelity::codec_quality)
    }

    fn estimate_encode_resources(
        &self,
        image: &zencodec::estimate::ImageCharacteristics,
        compute: &zencodec::estimate::ComputeEnvironment,
    ) -> zencodec::estimate::ResourceEstimate {
        use zencodec::estimate::ResourceEstimate;
        let effort = self.native_effort(image);
        let bpp = image.pixel_format().layout().bytes_per_pixel() as u8;
        match crate::heuristics::estimate_encode(image.width(), image.height(), bpp, effort) {
            Some(e) => ResourceEstimate::new(e.peak_memory_bytes, e.time_ms as u64)
                .with_peak_memory_bytes_max(e.peak_memory_bytes_max)
                .with_threading(crate::heuristics::encode_threading_info(effort))
                .at_cores(compute.cores()),
            None => ResourceEstimate::conservative(image).at_cores(compute.cores()),
        }
    }

    fn job(self) -> PngEncodeJob {
        PngEncodeJob {
            config: self,
            stop: None,
            metadata: None,
            metadata_requirement: None,
            discard_icc: false,
            limits: None,
            policy: None,
            canvas_width: 0,
            canvas_height: 0,
            loop_count: None,
        }
    }
}

// Match the actual mDCV writer and reader, including their f32 rounding.
fn mastering_is_exact(m: zenpixels::hdr::MasteringDisplay) -> bool {
    fn exact(v: f32, scale: f32, limit: f64) -> bool {
        if !v.is_finite() || v < 0.0 || f64::from(v / scale) > limit {
            return false;
        }
        let encoded = (v / scale).round() as u32;
        (encoded as f32 * scale).to_bits() == v.to_bits()
    }
    m.primaries_xy
        .iter()
        .flatten()
        .chain(m.white_point_xy.iter())
        .all(|&v| exact(v, 0.00002, f64::from(u16::MAX)))
        && exact(m.max_luminance, 0.0001, f64::from(u32::MAX))
        && exact(m.min_luminance, 0.0001, f64::from(u32::MAX))
}

fn retained_policy(
    policy: Option<zencodec::encode::EncodePolicy>,
    required: Option<&Metadata>,
) -> Option<zencodec::encode::EncodePolicy> {
    let Some(required) = required else {
        return policy;
    };
    if required.icc_profile.is_none() && required.cicp.is_none() {
        return policy;
    }
    let mut resolved = policy.unwrap_or_else(zencodec::encode::EncodePolicy::none);
    if resolved.color.is_none() {
        resolved.color = Some(zencodec::ColorEmitPolicy::Verbatim);
    }
    Some(resolved)
}

fn native_metadata_conflicts(required: &Metadata, config: &EncodeConfig) -> bool {
    required.cicp.is_some_and(|c| {
        c.matrix_coefficients != 0 || config.cicp.is_some_and(|native| native != c)
    }) || required.content_light_level.is_some_and(|c| {
        config.content_light_level_raw.is_some()
            || config.content_light_level.is_some_and(|native| native != c)
    }) || required.mastering_display.is_some_and(|m| {
        config.mastering_display_raw.is_some()
            || config.mastering_display.is_some_and(|native| native != m)
    })
}

/// Convert an APNG `(delay_num, delay_den)` rational delay into whole
/// milliseconds (`delay_den == 0` means centiseconds per the APNG spec).
fn apng_delay_ms(delay_num: u16, delay_den: u16) -> u64 {
    let den = if delay_den == 0 {
        100u64
    } else {
        u64::from(delay_den)
    };
    u64::from(delay_num).saturating_mul(1000) / den
}

fn check_required_metadata(
    required: &Metadata,
    actual: Option<&Metadata>,
    config: &EncodeConfig,
    discard_icc: bool,
) -> Result<(), At<PngError>> {
    let Some(actual) = actual else {
        return Err(at!(PngError::PolicyRejected(
            zencodec::errors::PolicyKind::Encode,
            "checked metadata was replaced".into()
        )));
    };
    if discard_icc && actual.icc_profile.is_some() {
        return Err(at!(PngError::from(
            zencodec::UnsupportedOperation::MetadataRetention
        )));
    }
    let mismatch = (required.icc_profile.is_some() && required.icc_profile != actual.icc_profile)
        || (required.exif.is_some() && required.exif != actual.exif)
        || (required.xmp.is_some() && required.xmp != actual.xmp)
        || (required.cicp.is_some() && required.cicp != actual.cicp)
        || (required.content_light_level.is_some()
            && required.content_light_level != actual.content_light_level)
        || (required.mastering_display.is_some()
            && required.mastering_display != actual.mastering_display)
        || required.orientation != actual.orientation
        || native_metadata_conflicts(required, config);
    if mismatch {
        return Err(at!(PngError::PolicyRejected(
            zencodec::errors::PolicyKind::Encode,
            "configuration would discard or replace required metadata".into()
        )));
    }
    Ok(())
}

// ── PngEncodeJob ─────────────────────────────────────────────────────

/// Per-operation PNG encode job.
#[derive(Clone)]
pub struct PngEncodeJob {
    config: PngEncoderConfig,
    stop: Option<zencodec::SharedPulse>,
    metadata: Option<Metadata>,
    metadata_requirement: Option<Metadata>,
    discard_icc: bool,
    limits: Option<ResourceLimits>,
    policy: Option<zencodec::encode::EncodePolicy>,
    canvas_width: u32,
    canvas_height: u32,
    loop_count: Option<u32>,
}

impl zencodec::encode::EncodeJob for PngEncodeJob {
    type Error = At<CodecError>;
    type Enc = PngEncoder;
    type RowEnc = PngRowEncoder;
    type AnimationFrameEnc = PngAnimationFrameEncoder;

    fn with_pulse(mut self, stop: zencodec::SharedPulse) -> Self {
        self.stop = Some(stop);
        self
    }

    fn with_unfiltered_metadata(mut self, meta: Metadata) -> Self {
        self.metadata = Some(meta);
        self
    }

    fn try_set_metadata_policy(
        &mut self,
        meta: Metadata,
        policy: zencodec::MetadataPolicy,
    ) -> Result<(), zencodec::encode::BoxedError> {
        let retained = zenmeta::metadata::filter(&meta, &policy);
        let unsupported = || {
            Box::new(zencodec::UnsupportedOperation::MetadataRetention)
                as zencodec::encode::BoxedError
        };
        let fields = policy.fields();
        let native = &self.config.config;
        if (fields.hdr.discards()
            && (native.content_light_level.is_some()
                || native.content_light_level_raw.is_some()
                || native.mastering_display.is_some()
                || native.mastering_display_raw.is_some()))
            || (fields.cicp.discards() && native.cicp.is_some())
            || (fields.exif != zencodec::exif::ExifPolicy::DISCARD_ALL
                && meta
                    .exif
                    .as_ref()
                    .is_some_and(|exif| zenmeta::exif::Exif::parse(exif).is_none()))
            || retained.diffuse_white.is_some()
            || retained
                .icc_profile
                .as_ref()
                .is_some_and(|v| v.is_empty() || v.len() > 1024 * 1024)
            || retained.xmp.as_ref().is_some_and(|v| {
                v.is_empty()
                    || v.len() > (u32::MAX as usize).saturating_sub(22)
                    || v.contains(&0)
                    || core::str::from_utf8(v).is_err()
            })
            || retained.exif.as_ref().is_some_and(|v| {
                v.is_empty() || v.len() > u32::MAX as usize || v.starts_with(b"Exif\0\0")
            })
            || (policy == zencodec::MetadataPolicy::PreserveExact
                && meta.exif.is_some()
                && retained.exif.is_none())
        {
            return Err(unsupported());
        }
        if let Some(exif) = &retained.exif {
            let parsed = zenmeta::exif::Exif::parse(exif).ok_or_else(unsupported)?;
            if retained.orientation != zencodec::Orientation::Identity
                && parsed.orientation() != Some(retained.orientation)
            {
                return Err(unsupported());
            }
        }
        if let Some(m) = retained.mastering_display
            && (retained.cicp.is_none() || !mastering_is_exact(m))
        {
            return Err(unsupported());
        }
        if native_metadata_conflicts(&retained, &self.config.config) {
            return Err(unsupported());
        }
        self.metadata = Some(retained.clone());
        self.metadata_requirement = Some(retained);
        self.discard_icc = matches!(fields.icc, zencodec::IccRetention::Drop);
        Ok(())
    }

    fn with_limits(mut self, limits: ResourceLimits) -> Self {
        self.limits = Some(limits);
        self
    }

    fn try_set_policy(
        &mut self,
        policy: zencodec::encode::EncodePolicy,
    ) -> Result<(), zencodec::UnsupportedOperation> {
        use zencodec::encode::EncodePolicy;
        if policy == EncodePolicy::none() {
            return Ok(());
        }
        let mut admitted = EncodePolicy::none();
        admitted.color = policy.color;
        // Any other field (`strict` or a field a later zencodec adds) differs.
        if admitted != policy {
            return Err(zencodec::UnsupportedOperation::EncodePolicy);
        }
        self.policy = Some(policy);
        Ok(())
    }

    fn try_set_resolution(
        &mut self,
        resolution: zencodec::Resolution,
    ) -> Result<(), zencodec::errors::ResolutionError> {
        use zencodec::ResolutionUnit;
        let (unit, native) = match resolution.unit {
            ResolutionUnit::Unknown => (ResolutionUnit::Unknown, crate::PhysUnit::Unknown),
            ResolutionUnit::Inch | ResolutionUnit::Centimeter | ResolutionUnit::Meter => {
                (ResolutionUnit::Meter, crate::PhysUnit::Meter)
            }
            _ => return Err(zencodec::errors::ResolutionError::Unsupported),
        };
        // pHYs uses PNG four-byte unsigned integers, limited by the format to
        // 2^31 - 1. Compute both fields before mutating the reusable job.
        let (x, y) = resolution.try_integer_density(unit, i32::MAX as u32)?;
        self.config.config.pixels_per_unit_x = Some(x);
        self.config.config.pixels_per_unit_y = Some(y);
        self.config.config.phys_unit = Some(native);
        Ok(())
    }

    fn with_canvas_size(mut self, width: u32, height: u32) -> Self {
        self.canvas_width = width;
        self.canvas_height = height;
        self
    }

    fn with_loop_count(mut self, count: Option<u32>) -> Self {
        self.loop_count = count;
        self
    }

    /// The plan [`EncodeJob::row_encoder`](zencodec::encode::EncodeJob::row_encoder)
    /// returns for this job and declaration: one ordered row pass, with the
    /// row mode's output timing.
    ///
    /// Runs the same validation, colour binding, limits, metadata policy and
    /// row-mode decision as `row_encoder`, without allocating rows or
    /// starting strip workers. Strip timing depends on the resolved worker
    /// count, so it can differ between hosts; the bytes do not.
    /// Retain this exact job: the plan describes it and nothing else. PNG
    /// never patches earlier bytes, so the declared access does not change the
    /// layout. Colour carriers are not reported yet (`carriers: None`,
    /// unknown). Errors are the job's own `At<CodecError>`, boxed.
    fn plan_encode(
        &self,
        declaration: &zencodec::encode::EncodeDeclaration,
    ) -> Result<zencodec::encode::EncodePlan, zencodec::encode::BoxedError> {
        self.check_retained()
            .map_err(|e| Box::new(CodecError::of(e)) as zencodec::encode::BoxedError)?;
        self.clone()
            .into_png_encoder()
            .prepare_rows(declaration)
            .map(png_encode_plan)
            .map_err(|e| Box::new(CodecError::of(e)) as zencodec::encode::BoxedError)
    }

    fn encoder(self) -> Result<PngEncoder, At<CodecError>> {
        self.check_retained().map_err(CodecError::of)?;
        Ok(self.into_png_encoder())
    }

    fn row_encoder(
        self,
        declaration: &zencodec::encode::EncodeDeclaration,
    ) -> Result<PngRowEncoder, At<CodecError>> {
        self.check_retained().map_err(CodecError::of)?;
        let mut inner = self.into_png_encoder();
        let timing = inner.begin_inner(declaration).map_err(CodecError::of)?;
        let plan = png_encode_plan(timing);
        Ok(PngRowEncoder {
            inner,
            plan,
            failed: false,
        })
    }

    fn animation_frame_encoder(self) -> Result<PngAnimationFrameEncoder, At<CodecError>> {
        // Frame pixel format isn't known until frames are pushed; the color-emit
        // resolver still classifies gray/CMYK from the ICC color space, and
        // APNG frames are RGB/RGBA, so a `None` channel count is correct here.
        self.check_retained().map_err(CodecError::of)?;
        let policy = retained_policy(self.policy, self.metadata_requirement.as_ref());
        let effective_meta = apply_encode_policy(
            self.metadata.as_ref(),
            policy.as_ref(),
            None,
            self.config.config.cicp,
        )
        .map_err(CodecError::of)?;
        self.config
            .validate_fidelity_layout(SampleLayout::RGBA8, true)
            .map_err(CodecError::of)?;
        let mut config = self.config.config.clone();
        let image = ImageCharacteristics::new(
            self.canvas_width,
            self.canvas_height,
            PixelFormat::RGBA8_SRGB,
        );
        config.compression = crate::Compression::Effort(self.config.native_effort(&image));
        if let Some(ref limits) = self.limits {
            apply_threading(&mut config, limits.threading());
        }
        let mut enc = PngAnimationFrameEncoder::new(
            config,
            self.canvas_width,
            self.canvas_height,
            effective_meta,
        );
        enc.adaptive_effort = self.config.operating.adaptive_base();
        enc.loop_count = self.loop_count.unwrap_or(0);
        enc.limits = self.limits;
        enc.stop = self.stop;
        enc.policy = policy;
        enc.metadata_requirement = self.metadata_requirement;
        enc.discard_icc = self.discard_icc;
        Ok(enc)
    }
}

impl PngEncodeJob {
    fn check_retained(&self) -> Result<(), At<PngError>> {
        if let Some(required) = &self.metadata_requirement {
            // A later best-effort replacement must not reinsert fields the
            // checked policy discarded. Pixel color binding happens later and
            // may add format-required color signaling independently.
            if self.metadata.as_ref() != Some(required) {
                return Err(at!(PngError::PolicyRejected(
                    zencodec::errors::PolicyKind::Encode,
                    "a later metadata setter conflicts with checked retention".into()
                )));
            }
            check_required_metadata(
                required,
                self.metadata.as_ref(),
                &self.config.config,
                self.discard_icc,
            )?;
            let policy = retained_policy(self.policy, Some(required));
            let effective = apply_encode_policy(
                self.metadata.as_ref(),
                policy.as_ref(),
                None,
                self.config.config.cicp,
            )?;
            check_required_metadata(
                required,
                effective.as_ref(),
                &self.config.config,
                self.discard_icc,
            )?;
        }
        Ok(())
    }
    /// Build the concrete [`PngEncoder`] (infallible). Shared by the
    /// [`EncodeJob::encoder`](zencodec::encode::EncodeJob::encoder) trait method
    /// (which returns the `At<CodecError>` envelope) and the codec's inherent
    /// `encode_*` convenience API (which returns the rich `At<PngError>`).
    fn into_png_encoder(self) -> PngEncoder {
        let policy = retained_policy(self.policy, self.metadata_requirement.as_ref());
        PngEncoder {
            config: self.config,
            stop: self.stop,
            metadata: self.metadata,
            metadata_requirement: self.metadata_requirement,
            discard_icc: self.discard_icc,
            limits: self.limits,
            policy,
            canvas_width: self.canvas_width,
            canvas_height: self.canvas_height,
            streaming: None,
            stream_out: false,
            declared: None,
            sent: 0,
            emitted: 0,
        }
    }
}

// ── PngEncoder ───────────────────────────────────────────────────────

/// Single-image PNG encoder.
pub struct PngEncoder {
    config: PngEncoderConfig,
    stop: Option<zencodec::SharedPulse>,
    metadata: Option<Metadata>,
    metadata_requirement: Option<Metadata>,
    discard_icc: bool,
    limits: Option<ResourceLimits>,
    policy: Option<zencodec::encode::EncodePolicy>,
    /// Canvas dimensions for push_rows mode (set via `with_canvas_size`).
    canvas_width: u32,
    canvas_height: u32,
    /// Streaming state, lazily initialized on first push_rows() call.
    streaming: Option<StreamingMode>,
    /// `begin` declared the image and chose a mode whose bytes are final as
    /// they are written: `pending_output` hands them out.
    stream_out: bool,
    /// Image-wide facts established before writing the header.
    declared: Option<EncodeDeclaration>,
    /// Bytes of the current output buffer already handed out.
    sent: usize,
    /// Bytes handed out and dropped from the buffer (for the output limit).
    emitted: u64,
}

/// Streaming mode selection for push_rows/finish.
enum StreamingMode {
    /// Buffer all pixel data, encode in finish() (effort > 1).
    Buffered(BufferedStreamingState),
    /// True streaming: emit stored DEFLATE blocks as rows arrive (effort 0).
    TrueStreaming(TrueStreamingState),
    /// Pre-filtered streaming: filter rows on arrival, compress in finish() (effort 1).
    /// Saves ~1× image size vs Buffered by eliminating the raw pixel buffer.
    PreFiltered(PreFilteredState),
    /// Strip streaming: compress each ~512 KiB strip as its last row arrives
    /// (efforts 1-15 without whole-image passes; see `StripStreamingState`).
    Strips(Box<StripStreamingState>),
}

impl StreamingMode {
    fn rows_pushed(&self) -> u32 {
        match self {
            Self::Buffered(s) => s.rows_pushed,
            Self::Strips(s) => s.rows_pushed,
            Self::TrueStreaming(s) => s.rows_pushed,
            Self::PreFiltered(s) => s.rows_pushed,
        }
    }
}

/// Strip streaming state (`push_rows` with a canvas height, an effort the
/// multi-threaded strip encoder runs, all downcasts and near-lossless off,
/// no `iDOT` segments, and an image of at least two strips). The output is
/// byte-identical to a one-shot encode of the same rows with
/// `with_threading(ThreadingPolicy::Parallel)` on two or more threads; memory is one strip of rows
/// plus the compressed output instead of the image.
struct StripStreamingState {
    /// Signature, IHDR, metadata, the IDAT length placeholder and type, then
    /// the zlib stream as strips complete. With per-strip framing (streaming
    /// output after `begin`): signature, IHDR, metadata, then one IDAT chunk
    /// per completed strip.
    output: Vec<u8>,
    /// Where the single IDAT's length goes (`Continuous` framing only).
    idat_len_pos: usize,
    framing: crate::encoder::compress::StripFraming,
    stream: crate::encoder::compress::StripStream,
    /// One `push_rows` call's rows in PNG byte order.
    pending: Vec<u8>,
    row_bytes: usize,
    rows_pushed: u32,
    /// Serialized `AfterIdat` unknown chunks, written before `IEND`.
    tail: Vec<u8>,
}

/// Buffered state: accumulates raw pixel bytes, delegates to encode_raw in finish().
struct BufferedStreamingState {
    /// Accumulated raw pixel bytes in PNG's native byte order.
    pixel_data: Vec<u8>,
    /// PNG color type (0=Gray, 2=RGB, 4=GrayAlpha, 6=RGBA).
    color_type: crate::encode::ColorType,
    /// PNG bit depth.
    bit_depth: crate::encode::BitDepth,
    /// Bytes per row (width × bpp, no filter byte).
    row_bytes: usize,
    /// Rows received so far.
    rows_pushed: u32,
}

/// True streaming state: writes PNG output incrementally as rows arrive.
///
/// At effort 0, rows are written as stored DEFLATE blocks (no compression).
/// This avoids buffering the full image — only one previous row is kept for
/// filtering. Output bytes are built directly in the output Vec.
struct TrueStreamingState {
    /// Growing PNG output (signature + IHDR + metadata already written).
    output: Vec<u8>,
    /// Scratch buffer for format conversion (row_bytes). Only allocated for
    /// formats that need conversion (float, 16-bit, BGRA); empty otherwise.
    convert_buf: Vec<u8>,
    /// Bytes per row (width × bpp, no filter byte).
    row_bytes: usize,
    /// Rows received so far.
    rows_pushed: u32,
    /// Running Adler-32 checksum for zlib.
    adler: u32,
    /// Position of IDAT length field in output (for backpatching).
    idat_len_pos: usize,
    /// Remaining bytes in current stored DEFLATE block.
    block_remaining: usize,
    /// Remaining filtered bytes in the entire image.
    filtered_remaining: usize,
    /// Serialized `AfterIdat` unknown chunks, written before `IEND`.
    tail: Vec<u8>,
    /// Streaming output (after `begin`): the IDAT CRC so far and the output
    /// index it covers up to, so bytes can be handed out before `finish`.
    crc: Option<(u32, usize)>,
}

/// Pre-filtered streaming state: filters rows on arrival, compresses in finish().
///
/// At effort 1, the single Paeth filter is applied per-row as data arrives.
/// The filtered bytes (filter_byte + row_data per row) accumulate in `filtered_data`.
/// On finish(), the buffer is compressed with Turbo and assembled into a PNG.
///
/// Peak memory: ~1× image (filtered data) + compressed output.
/// vs Buffered: ~2× image (raw pixels + filter pass inside compress_filtered).
struct PreFilteredState {
    /// PNG preamble: signature + IHDR + metadata chunks.
    preamble: Vec<u8>,
    /// Accumulated pre-filtered row data ([filter_byte, filtered_row...] per row).
    filtered_data: Vec<u8>,
    /// Previous row in PNG byte order (for Paeth reference). Zeroed for first row.
    prev_row: Vec<u8>,
    /// Scratch buffer for format conversion (row_bytes).
    convert_buf: Vec<u8>,
    /// PNG filter type (4 = Paeth).
    filter_type: u8,
    /// Bytes per pixel in PNG output format.
    bpp: usize,
    /// Bytes per row (width × bpp, no filter byte).
    row_bytes: usize,
    /// Rows received so far.
    rows_pushed: u32,
    /// PNG color type.
    color_type: crate::encode::ColorType,
    /// PNG bit depth.
    bit_depth: crate::encode::BitDepth,
    /// Zenflate compression effort for finish().
    /// The zenflate level effort 1 compresses at (one-shot and streaming match).
    level: zenflate::CompressionLevel,
    /// Serialized `AfterIdat` unknown chunks, written before `IEND`.
    tail: Vec<u8>,
}

impl PngEncoder {
    fn check_retained_color(&self, channels: Option<u8>) -> Result<(), At<PngError>> {
        if let Some(required) = &self.metadata_requirement {
            check_required_metadata(
                required,
                self.metadata.as_ref(),
                &self.config.config,
                self.discard_icc,
            )?;
            let effective = apply_encode_policy(
                self.metadata.as_ref(),
                self.policy.as_ref(),
                channels,
                self.config.config.cicp,
            )?;
            check_required_metadata(
                required,
                effective.as_ref(),
                &self.config.config,
                self.discard_icc,
            )?;
        }
        Ok(())
    }

    fn config_with_threading(&self) -> EncodeConfig {
        let mut config = self.config.config.clone();
        if let Some(ref limits) = self.limits {
            apply_threading(&mut config, limits.threading());
        }
        config
    }

    fn do_encode(
        &self,
        bytes: &[u8],
        w: u32,
        h: u32,
        color_type: crate::encode::ColorType,
    ) -> Result<EncodeOutput, At<PngError>> {
        self.do_encode_with_depth(bytes, w, h, color_type, crate::encode::BitDepth::Eight)
    }

    fn do_encode_with_depth(
        &self,
        bytes: &[u8],
        w: u32,
        h: u32,
        color_type: crate::encode::ColorType,
        bit_depth: crate::encode::BitDepth,
    ) -> Result<EncodeOutput, At<PngError>> {
        let pulse: &dyn how_far::Pulse = match self.stop {
            Some(ref s) => s,
            None => &how_far::NoPulse,
        };
        // Pre-flight stop check
        pulse.check().map_err(|e| at!(PngError::from(e)))?;
        // Pre-flight limit checks
        let channels: u64 = match color_type {
            crate::encode::ColorType::Grayscale => 1,
            crate::encode::ColorType::Rgb => 3,
            crate::encode::ColorType::GrayscaleAlpha => 2,
            crate::encode::ColorType::Rgba => 4,
        };
        let depth_bytes: u64 = match bit_depth {
            crate::encode::BitDepth::Eight => 1,
            crate::encode::BitDepth::Sixteen => 2,
        };
        self.check_encode_limits(w, h, channels * depth_bytes)?;
        let config = self.config_with_threading();
        // Apply encode policy to filter metadata and resolve color emission.
        let effective_meta = apply_encode_policy(
            self.metadata.as_ref(),
            self.policy.as_ref(),
            Some(color_type.channels()),
            self.config.config.cicp,
        )?;
        let meta_ref = effective_meta.as_ref();
        #[cfg(feature = "quantize")]
        if self.config.has_checked_palette() {
            use how_far::{PhaseSpec, ProgressExt, Total};
            debug_assert!(matches!(
                color_type,
                crate::encode::ColorType::Rgb | crate::encode::ColorType::Rgba
            ));
            debug_assert_eq!(bit_depth, crate::encode::BitDepth::Eight);
            let expanded;
            let rgba_bytes: &[u8] = if color_type == crate::encode::ColorType::Rgb {
                let mut buf = Vec::with_capacity((w as usize) * (h as usize) * 4);
                for rgb in bytes.as_chunks::<3>().0 {
                    buf.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
                }
                expanded = buf;
                &expanded
            } else {
                bytes
            };
            let source = self.declared.as_ref().ok_or_else(|| {
                at!(PngError::InvalidState(
                    "missing palette input format".into()
                ))
            })?;
            let rgba = palette_view(rgba_bytes, w, h, &source.pixel_format)?;
            let work_units = u64::from(h).max(1);
            let result = crate::error::run_single_stage(
                pulse,
                PhaseSpec::new("quantize_encode", 1, Total::Exact(work_units)).units("rows"),
                |stage_pulse| -> Result<crate::AutoEncodeResult, At<PngError>> {
                    let result = crate::encode_auto(
                        rgba,
                        &config,
                        &*crate::default_quantizer(),
                        crate::QualityGate::MaxMpe(quality_to_mpe(
                            self.config.quality.expect("palette quality"),
                        )),
                        meta_ref,
                        Some(stage_pulse),
                    )?;
                    if stage_pulse.may_report() || stage_pulse.may_stop() {
                        stage_pulse
                            .step(work_units)
                            .map_err(|e| at!(PngError::from(e)))?;
                    }
                    Ok(result)
                },
            )?;
            return self.finish_output(result.data);
        }
        let data = crate::encode::encode_raw_with_pulse(
            bytes,
            w,
            h,
            color_type,
            bit_depth,
            meta_ref,
            &config,
            pulse,
            config.compression_deadline(),
        )?;
        // Post-encode output size check
        if let Some(ref limits) = self.limits {
            limits
                .check_output_size(data.len() as u64)
                .map_err(|e| at!(PngError::LimitExceeded(e)))?;
        }
        Ok(EncodeOutput::new(data, ImageFormat::Png))
    }
}

/// What the stored samples mean, beyond the sRGB default.
#[derive(Clone, Debug, PartialEq)]
enum StoredColor {
    /// The pixels assert nothing beyond the format default.
    Default,
    /// This profile describes the stored samples.
    Icc(alloc::sync::Arc<[u8]>),
    /// These code points describe the stored samples.
    Cicp(zenpixels::Cicp),
    /// PNG gamma and chromaticities for interpretations outside the CICP table.
    Legacy {
        gamma: Option<u32>,
        chromaticities: Option<crate::decode::PngChromaticities>,
    },
}

impl StoredColor {
    fn parts(&self) -> (Option<&[u8]>, Option<zenpixels::Cicp>) {
        match self {
            Self::Default => (None, None),
            Self::Icc(icc) => (Some(icc), None),
            Self::Cicp(cicp) => (None, Some(*cicp)),
            Self::Legacy { .. } => (None, None),
        }
    }
}

/// `primaries` with the sRGB transfer: the 8-bit sRGB storage of linear
/// samples in those primaries.
fn srgb_encoded(primaries: Primaries, gray: bool) -> Result<StoredColor, At<PngError>> {
    if gray || primaries == Primaries::Bt709 {
        return Ok(StoredColor::Default);
    }
    primaries
        .to_cicp()
        .map(|code| StoredColor::Cicp(zenpixels::Cicp::new(code, 13, 0, true)))
        .ok_or_else(|| {
            at!(PngError::InvalidInput(
                "these primaries have no code point; attach their ICC profile to the pixels".into()
            ))
        })
}

fn set_stored_color(
    stored: StoredColor,
    metadata: &mut Option<Metadata>,
    config: &mut EncodeConfig,
    gray: bool,
) {
    match stored {
        StoredColor::Default => {}
        StoredColor::Icc(icc) => {
            metadata.get_or_insert_with(Metadata::none).icc_profile = Some(icc)
        }
        StoredColor::Cicp(cicp) if !is_default_cicp(cicp, gray) => config.cicp = Some(cicp),
        StoredColor::Cicp(_) => {}
        StoredColor::Legacy {
            gamma,
            chromaticities,
        } => {
            config.source_gamma = gamma;
            config.chromaticities = chromaticities;
        }
    }
}

fn png_gamma_code(value: f64) -> Option<u32> {
    if value >= 0.5 && value < f64::from(u32::MAX) + 0.5 {
        Some((value + 0.5) as u32)
    } else {
        None
    }
}

/// sRGB/BT.709 code points: PNG leaves those untagged.
fn is_default_cicp(cicp: zenpixels::Cicp, gray: bool) -> bool {
    cicp.full_range
        && matches!(cicp.transfer_characteristics, 2 | 13)
        && (gray || matches!(cicp.color_primaries, 1 | 2))
}

/// The primaries and transfer a description identifies; `None` for an
/// unidentified profile or code points zenpixels cannot name. An empty
/// description is the sRGB default.
fn identify(
    (icc, cicp): (Option<&[u8]>, Option<zenpixels::Cicp>),
) -> Option<(Primaries, Transfer)> {
    match (icc, cicp) {
        (Some(icc), _) => zenpixels::icc::IccIdentification::from_icc(icc)
            .map(|id| (id.primaries(), id.transfer())),
        (None, Some(cicp)) => Some((
            Primaries::from_cicp(cicp.color_primaries)?,
            Transfer::from_cicp(cicp.transfer_characteristics)?,
        )),
        (None, None) => Some((Primaries::Bt709, Transfer::Srgb)),
    }
}

/// Whether two descriptions mean the same: identical profile bytes or code
/// points, or the same identified primaries and transfer (only the transfer
/// for grayscale samples).
fn same_meaning(
    a: (Option<&[u8]>, Option<zenpixels::Cicp>),
    b: (Option<&[u8]>, Option<zenpixels::Cicp>),
    gray: bool,
) -> bool {
    if a.0.is_some() && a.0 == b.0 || a.0.is_none() && b.0.is_none() && a.1 == b.1 {
        return true;
    }
    let full_range = |(icc, cicp): (Option<&[u8]>, Option<Cicp>)| {
        icc.is_some() || cicp.is_none_or(|c| c.full_range)
    };
    if full_range(a) != full_range(b) {
        return false;
    }
    match (identify(a), identify(b)) {
        (Some(a), Some(b)) => a.1.same_curve(b.1) && (gray || a.0 == b.0),
        _ => false,
    }
}

fn png_encode_plan(timing: zencodec::encode::OutputTiming) -> zencodec::encode::EncodePlan {
    let retention = if timing.streams() {
        zencodec::encode::InputRetention::BoundedStrip { max_rows: 1 }
    } else {
        zencodec::encode::InputRetention::FullFrame
    };
    zencodec::encode::EncodePlan::rows(timing).with_retention(retention)
}

/// Incremental row-by-row PNG encoder returned by
/// [`PngEncodeJob::row_encoder`](zencodec::encode::EncodeJob::row_encoder).
///
/// Supply origin and HDR in [`EncodeDeclaration::with_pixel_metadata`] before
/// startup. The header may be ready before the first push. Strips may omit
/// those facts or repeat them unchanged. Only a fully buffered job without
/// declared metadata can adopt them from its first nonempty strip.
pub struct PngRowEncoder {
    failed: bool,
    inner: PngEncoder,
    plan: zencodec::encode::EncodePlan,
}

impl zencodec::encode::Encoder for PngEncoder {
    type Error = At<CodecError>;

    fn reject(op: zencodec::UnsupportedOperation) -> At<CodecError> {
        PngError::from(op).into()
    }

    fn encode(self, pixels: PixelView<'_>) -> Result<EncodeOutput, At<CodecError>> {
        // The usage paths are exclusive.
        if self.declared.is_some() || self.streaming.is_some() {
            return Err(CodecError::of(at!(PngError::InvalidState(
                "encode after begin or push_rows".into()
            ))));
        }
        self.encode_inner(pixels).map_err(CodecError::of)
    }
}

impl PngRowEncoder {
    fn check_active(&self) -> Result<(), At<CodecError>> {
        if self.failed {
            return Err(CodecError::of(at!(PngError::InvalidState(
                "row encoder failed earlier".into()
            ))));
        }
        Ok(())
    }
}

impl zencodec::encode::RowEncoder for PngRowEncoder {
    type Error = At<CodecError>;

    fn reject(op: zencodec::UnsupportedOperation) -> At<CodecError> {
        PngError::from(op).into()
    }

    fn plan(&self) -> &zencodec::encode::EncodePlan {
        &self.plan
    }

    fn preferred_strip_height(&self) -> u32 {
        1 // PNG uses row-at-a-time filtering
    }

    fn push_rows(&mut self, rows: PixelView<'_>) -> Result<(), At<CodecError>> {
        self.check_active()?;
        self.inner
            .push_rows_inner(rows)
            .inspect_err(|_| self.failed = true)
            .map_err(CodecError::of)
    }

    fn pending_output(&self) -> &[u8] {
        if !self.inner.stream_out {
            return &[];
        }
        match &self.inner.streaming {
            Some(StreamingMode::TrueStreaming(st)) => &st.output[self.inner.sent..],
            Some(StreamingMode::Strips(st)) => &st.output[self.inner.sent..],
            _ => &[],
        }
    }

    fn consume_output(&mut self, n: usize) {
        if !self.inner.stream_out {
            return;
        }
        let len = self.pending_output().len() + self.inner.sent;
        self.inner.sent = (self.inner.sent + n).min(len);
        // Reclaim sent bytes when all are gone (a driver draining after every
        // push), or when they dominate the buffer.
        if self.inner.sent == len || (self.inner.sent >= 64 * 1024 && self.inner.sent > len / 2) {
            match &mut self.inner.streaming {
                Some(StreamingMode::TrueStreaming(st)) => st.drop_front(self.inner.sent),
                Some(StreamingMode::Strips(st)) => {
                    st.output.drain(..self.inner.sent);
                }
                _ => return,
            }
            self.inner.emitted += self.inner.sent as u64;
            self.inner.sent = 0;
        }
    }

    /// Hands over the output buffer itself when `into` is empty and nothing
    /// was partly consumed; otherwise copies.
    fn take_output(&mut self, into: &mut Vec<u8>) {
        let pending = self.pending_output().len();
        if pending == 0 {
            return;
        }
        if !(into.is_empty() && self.inner.sent == 0) {
            into.extend_from_slice(self.pending_output());
            self.consume_output(pending);
            return;
        }
        match &mut self.inner.streaming {
            Some(StreamingMode::TrueStreaming(st)) => *into = st.take_all(),
            Some(StreamingMode::Strips(st)) => {
                let capacity = st.output.len();
                *into = core::mem::replace(&mut st.output, Vec::with_capacity(capacity));
            }
            _ => unreachable!("bytes pending only while streaming"),
        }
        self.inner.emitted += pending as u64;
    }

    fn finish_output(
        self,
    ) -> Result<zencodec::output_patch::OutputFinish<EncodeOutput>, At<CodecError>> {
        self.check_active()?;
        self.inner
            .finish_inner()
            .map(zencodec::output_patch::OutputFinish::forward)
            .map_err(CodecError::of)
    }
}

impl PngEncoder {
    /// Carry a non-sRGB pixel descriptor into the `cICP` chunk.
    ///
    /// A descriptor says what the samples ARE; without a colour chunk the file
    /// does not, and a PNG with no colour chunk reads back as sRGB by
    /// convention. So handing this encoder PQ or Display-P3 samples and getting
    /// a silently sRGB-labelled file was possible whenever the caller did not
    /// also pass `with_cicp` by hand — the pixels were right and the file lied
    /// about them. Now the descriptor supplies the code points itself.
    ///
    /// An explicit `with_cicp` still wins: the caller may know something the
    /// descriptor cannot express. sRGB/BT.709 stays untagged, which is the
    /// conventional and smallest encoding for the overwhelmingly common case.
    /// f32 input is stored as 8-bit sRGB (`linear_to_srgb_u8_*`). A caller's
    /// cICP saying "linear" described the input, not the file: move its
    /// transfer to sRGB, keeping the primaries.
    fn describe_stored_f32(&mut self, desc: &PixelFormat) {
        if desc.layout().sample() != zenpixels::SampleType::F32 {
            return;
        }
        let to_srgb = |c: &mut zencodec::Cicp| {
            if c.transfer_characteristics == 8 {
                c.transfer_characteristics = 13;
            }
        };
        if let Some(c) = self.config.config.cicp.as_mut() {
            to_srgb(c);
        }
        if let Some(c) = self.metadata.as_mut().and_then(|m| m.cicp.as_mut()) {
            to_srgb(c);
        }
    }

    fn stored_color(spec: &PixelFormat) -> Result<StoredColor, At<PngError>> {
        let gray = spec.layout().order().is_gray_family();
        let float = spec.layout().sample() == SampleType::F32;
        let refuse = |reason: &str| Err(at!(PngError::InvalidInput(reason.into())));
        if !spec.layout().packing().is_full() || spec.color().alpha() == AlphaMode::Premultiplied {
            return refuse("PNG requires full-width samples and unassociated alpha");
        }
        if spec.color().diffuse_white().is_some()
            || matches!(spec.transfer(), Some(Transfer::Hlg(HlgMode::Display(_))))
        {
            return refuse("PNG cannot represent this diffuse white or HLG display rendering");
        }
        if let ColorSpace::Icc { profile, .. } = &spec.color() {
            let expected = if gray {
                zenpixels::IccColorSpace::Gray
            } else {
                zenpixels::IccColorSpace::Rgb
            };
            if zenpixels::IccColorSpace::from_icc(profile) != Some(expected) {
                return refuse("the pixels' ICC profile does not describe their channels");
            }
            if !float {
                return Ok(StoredColor::Icc(profile.clone()));
            }
            return match zenpixels::icc::IccIdentification::from_icc(profile) {
                Some(id) if id.transfer() == Transfer::Linear => srgb_encoded(id.primaries(), gray),
                _ => refuse("the pixels' ICC profile does not identify linear samples"),
            };
        }
        let (primaries, custom_primaries, transfer, range) = match *spec.color() {
            ColorSpace::Gray {
                transfer, range, ..
            } => (Some(Primaries::Bt709), None, transfer, range),
            ColorSpace::Rgb {
                primaries,
                transfer,
                range,
                ..
            } => (Some(primaries), None, transfer, range),
            ColorSpace::RgbCustom {
                ref primaries,
                transfer,
                range,
                ..
            } => (None, Some(**primaries), transfer, range),
            ColorSpace::Untagged { .. } => return Ok(StoredColor::Default),
            _ => return refuse("the pixels' color space cannot be stored in PNG"),
        };
        if float {
            if transfer != Transfer::Linear || range != SignalRange::Full {
                return refuse("the PNG f32 path requires full-range linear samples");
            }
            let Some(primaries) = primaries else {
                return refuse("the PNG f32 path requires named primaries");
            };
            return srgb_encoded(primaries, gray);
        }
        if range == SignalRange::Full
            && (matches!(transfer, Transfer::Gamma(_))
                || (custom_primaries.is_some() && transfer == Transfer::Srgb))
        {
            let gamma = match transfer {
                Transfer::Gamma(gamma) => Some(
                    png_gamma_code(100_000.0_f64 / f64::from(gamma.exponent())).ok_or_else(
                        || {
                            at!(PngError::InvalidInput(
                                "the decoding gamma has no PNG gAMA code".into()
                            ))
                        },
                    )?,
                ),
                _ => None,
            };
            let chromaticities = if let Some(p) = custom_primaries {
                let quantize = |value: f32| (f64::from(value) * 100_000.0 + 0.5) as i32;
                Some(crate::decode::PngChromaticities {
                    white_x: quantize(p.white_point().x()),
                    white_y: quantize(p.white_point().y()),
                    red_x: quantize(p.red().x()),
                    red_y: quantize(p.red().y()),
                    green_x: quantize(p.green().x()),
                    green_y: quantize(p.green().y()),
                    blue_x: quantize(p.blue().x()),
                    blue_y: quantize(p.blue().y()),
                })
            } else {
                match primaries {
                    Some(Primaries::Bt709 | Primaries::Unknown) => None,
                    _ => {
                        return refuse(
                            "the gamma/primaries combination needs an explicit PNG color carrier",
                        );
                    }
                }
            };
            return Ok(StoredColor::Legacy {
                gamma,
                chromaticities,
            });
        }
        if let Some(cicp) = spec.color().project_cicp().ok().or_else(|| {
            if gray {
                transfer
                    .to_cicp()
                    .map(|code| Cicp::new(1, code, 0, range == SignalRange::Full))
            } else {
                None
            }
        }) {
            return Ok(StoredColor::Cicp(cicp));
        }
        if range == SignalRange::Full
            && matches!(transfer, Transfer::Srgb | Transfer::Unknown)
            && matches!(primaries, Some(Primaries::Bt709 | Primaries::Unknown))
        {
            return Ok(StoredColor::Default);
        }
        refuse("the pixels' color has no PNG carrier")
    }

    fn bind_color(&mut self, spec: &PixelFormat) -> Result<(), At<PngError>> {
        Self::bind_png_color(spec, &mut self.config.config, &mut self.metadata)
    }

    pub(crate) fn bind_origin(
        pixels: &PixelView<'_>,
        config: &mut EncodeConfig,
        metadata: &mut Option<Metadata>,
    ) -> crate::error::Result<()> {
        Self::bind_pixel_metadata(
            pixels.format(),
            &zencodec::decode::RowMetadata::from_view(pixels),
            config,
            metadata,
        )
    }

    fn bind_pixel_metadata(
        spec: &PixelFormat,
        source: &zencodec::decode::RowMetadata,
        config: &mut EncodeConfig,
        metadata: &mut Option<Metadata>,
    ) -> crate::error::Result<()> {
        config.content_light_level = config
            .content_light_level
            .or(source.hdr.content_light_level);
        config.mastering_display = config.mastering_display.or(source.hdr.mastering);
        // A conversion can leave the original wire codes stale.
        if let Some(origin) = source.origin.as_ref()
            && let Some(cicp) = origin.cicp()
            && cicp.matrix_coefficients == 0
            && let StoredColor::Cicp(current) = Self::stored_color(spec)?
            && same_meaning(
                (None, Some(current)),
                (None, Some(cicp)),
                spec.layout().order().is_gray_family(),
            )
        {
            if config.cicp.is_none() && metadata.as_ref().is_none_or(|m| m.cicp.is_none()) {
                config.cicp = Some(cicp);
            }
            // A matching cICP does not establish that its companion ICC
            // still describes the current pixels after a conversion.
            if let Some(icc) = origin.icc()
                && same_meaning(
                    (Some(icc), None),
                    (None, Some(current)),
                    spec.layout().order().is_gray_family(),
                )
                && metadata.as_ref().is_none_or(|m| m.icc_profile.is_none())
            {
                metadata.get_or_insert_with(Metadata::none).icc_profile = Some(icc.clone());
            }
        }
        Ok(())
    }

    pub(crate) fn bind_png_color(
        spec: &PixelFormat,
        config: &mut EncodeConfig,
        metadata: &mut Option<Metadata>,
    ) -> Result<(), At<PngError>> {
        spec.validate().map_err(crate::error::invalid_buffer)?;
        if config.srgb_intent.is_some_and(|intent| intent > 3) {
            return Err(at!(PngError::InvalidInput(
                "invalid sRGB rendering intent".into()
            )));
        }
        let stored = Self::stored_color(spec)?;
        let written = (
            metadata.as_ref().and_then(|m| m.icc_profile.as_deref()),
            config.cicp.or(metadata.as_ref().and_then(|m| m.cicp)),
        );
        let gray = spec.layout().order().is_gray_family();
        if let (Some(a), Some(b)) = (config.cicp, metadata.as_ref().and_then(|m| m.cicp))
            && a != b
        {
            return Err(at!(PngError::InvalidInput(
                "conflicting cICP declarations".into()
            )));
        }
        if let (Some(icc), Some(cicp)) = written
            && zenpixels::icc::IccIdentification::from_icc(icc).is_some()
            && !same_meaning((Some(icc), None), (None, Some(cicp)), gray)
        {
            return Err(at!(PngError::InvalidInput(
                "incompatible ICC and cICP declarations".into()
            )));
        }
        let legacy = config.source_gamma.is_some() || config.chromaticities.is_some();
        if !matches!(spec.color(), ColorSpace::Untagged { .. })
            && ((written != (None, None) && (legacy || config.srgb_intent.is_some()))
                || (legacy && config.srgb_intent.is_some())
                || (legacy && !matches!(stored, StoredColor::Default | StoredColor::Legacy { .. }))
                || (config.srgb_intent.is_some()
                    && matches!(stored, StoredColor::Icc(_) | StoredColor::Cicp(_))
                    && !same_meaning(stored.parts(), (None, None), gray)))
        {
            return Err(at!(PngError::InvalidInput(
                "conflicting PNG color carriers".into()
            )));
        }
        if written != (None, None) {
            if matches!(stored, StoredColor::Legacy { .. })
                || stored != StoredColor::Default
                    && !same_meaning(
                        written,
                        stored.parts(),
                        spec.layout().order().is_gray_family(),
                    )
            {
                return Err(at!(PngError::InvalidInput(
                    "the job's colour description contradicts the pixels' current colour".into()
                )));
            }
            if let StoredColor::Icc(profile) = stored {
                let m = metadata.get_or_insert_with(Metadata::none);
                if m.icc_profile
                    .as_ref()
                    .is_some_and(|other| other != &profile)
                {
                    return Err(at!(PngError::InvalidInput(
                        "job ICC differs from the pixel profile".into()
                    )));
                }
                m.icc_profile = Some(profile);
            }
            return Ok(());
        }
        if let StoredColor::Legacy {
            gamma,
            chromaticities,
        } = &stored
            && (config.srgb_intent.is_some()
                || config.source_gamma.is_some_and(|code| Some(code) != *gamma)
                || config.chromaticities.is_some() && config.chromaticities != *chromaticities)
        {
            return Err(at!(PngError::InvalidInput(
                "the configured PNG color chunks contradict the pixels' gamma or chromaticities"
                    .into()
            )));
        }
        set_stored_color(
            stored,
            metadata,
            config,
            spec.layout().order().is_gray_family(),
        );
        Ok(())
    }

    fn encode_inner(mut self, pixels: PixelView<'_>) -> Result<EncodeOutput, At<PngError>> {
        use linear_srgb::default::{linear_to_srgb_u8_rgba_slice, linear_to_srgb_u8_slice};
        use zenpixels::SampleLayout;

        // PNG forbids a zero width or height (IHDR); `begin` refuses them too.
        if pixels.width() == 0 || pixels.height() == 0 {
            return Err(at!(PngError::InvalidInput(alloc::format!(
                "PNG cannot encode a {}x{} image",
                pixels.width(),
                pixels.height()
            ))));
        }

        let declaration = declaration::from_view(&pixels);
        self.bind_declaration(&declaration)?;
        self.verify_depth(&declaration, &pixels)?;
        self.declared = Some(declaration);

        let w = pixels.width();
        let h = pixels.height();
        // Policy-filtered metadata for auto-indexed paths (used by auto-quantize paths)
        #[cfg(any(feature = "quantize", feature = "imagequant", feature = "quantette"))]
        let effective_meta = apply_encode_policy(
            self.metadata.as_ref(),
            self.policy.as_ref(),
            Some(pixels.format().layout().channels() as u8),
            self.config.config.cicp,
        )?;
        #[cfg(any(feature = "quantize", feature = "imagequant", feature = "quantette"))]
        let meta_ref = effective_meta.as_ref();

        match pixels.format().layout() {
            SampleLayout::RGB8 => {
                let bytes = contiguous_bytes(&pixels)?;
                self.do_encode(&bytes, w, h, crate::encode::ColorType::Rgb)
            }
            SampleLayout::RGBA8 => {
                // Auto-indexed path when not lossless and quality < 100
                #[cfg(any(feature = "quantize", feature = "imagequant", feature = "quantette"))]
                if !self.config.lossless
                    && !self.config.has_checked_palette()
                    && let Some(q) = self.config.quality
                    && q < 100.0
                {
                    let img = pixels.reborrow();
                    let mpe = quality_to_mpe(q);
                    let quantizer = crate::default_quantizer();
                    let config = self.config_with_threading();
                    let result = crate::encode_auto(
                        img,
                        &config,
                        &*quantizer,
                        crate::QualityGate::MaxMpe(mpe),
                        meta_ref,
                        self.stop.as_ref().map(|s| s.as_pulse()),
                    )?;
                    return Ok(EncodeOutput::new(result.data, ImageFormat::Png));
                }

                let bytes = contiguous_bytes(&pixels)?;
                self.do_encode(&bytes, w, h, crate::encode::ColorType::Rgba)
            }
            SampleLayout::GRAY8 => {
                let bytes = contiguous_bytes(&pixels)?;
                self.do_encode(&bytes, w, h, crate::encode::ColorType::Grayscale)
            }
            SampleLayout::GRAYA8 => {
                let bytes = contiguous_bytes(&pixels)?;
                self.do_encode(&bytes, w, h, crate::encode::ColorType::GrayscaleAlpha)
            }
            SampleLayout::GRAYA16 => {
                let bytes = contiguous_bytes(&pixels)?;
                let be = native_to_be_16(&bytes);
                self.do_encode_with_depth(
                    &be,
                    w,
                    h,
                    crate::encode::ColorType::GrayscaleAlpha,
                    crate::encode::BitDepth::Sixteen,
                )
            }
            SampleLayout::RGB16 => {
                let bytes = contiguous_bytes(&pixels)?;
                let be = native_to_be_16(&bytes);
                self.do_encode_with_depth(
                    &be,
                    w,
                    h,
                    crate::encode::ColorType::Rgb,
                    crate::encode::BitDepth::Sixteen,
                )
            }
            SampleLayout::RGBA16 => {
                let bytes = contiguous_bytes(&pixels)?;
                let be = native_to_be_16(&bytes);
                self.do_encode_with_depth(
                    &be,
                    w,
                    h,
                    crate::encode::ColorType::Rgba,
                    crate::encode::BitDepth::Sixteen,
                )
            }
            SampleLayout::GRAY16 => {
                let bytes = contiguous_bytes(&pixels)?;
                let be = native_to_be_16(&bytes);
                self.do_encode_with_depth(
                    &be,
                    w,
                    h,
                    crate::encode::ColorType::Grayscale,
                    crate::encode::BitDepth::Sixteen,
                )
            }
            SampleLayout::RGBF32 => {
                let src = contiguous_bytes(&pixels)?;
                let floats: &[f32] = bytemuck::cast_slice(&src);
                let mut srgb = vec![0u8; floats.len()];
                linear_to_srgb_u8_slice(floats, &mut srgb);
                self.do_encode(&srgb, w, h, crate::encode::ColorType::Rgb)
            }
            SampleLayout::RGBAF32 => {
                let src = contiguous_bytes(&pixels)?;
                let floats: &[f32] = bytemuck::cast_slice(&src);
                let mut srgb = vec![0u8; floats.len()];
                linear_to_srgb_u8_rgba_slice(floats, &mut srgb);

                // Auto-indexed path when not lossless and quality < 100
                #[cfg(any(feature = "quantize", feature = "imagequant", feature = "quantette"))]
                if !self.config.lossless
                    && !self.config.has_checked_palette()
                    && let Some(q) = self.config.quality
                    && q < 100.0
                {
                    let img = palette_view(&srgb, w, h, pixels.format())?.with_hdr(pixels.hdr());
                    let mpe = quality_to_mpe(q);
                    let quantizer = crate::default_quantizer();
                    let config = self.config_with_threading();
                    let result = crate::encode_auto(
                        img,
                        &config,
                        &*quantizer,
                        crate::QualityGate::MaxMpe(mpe),
                        meta_ref,
                        self.stop.as_ref().map(|s| s.as_pulse()),
                    )?;
                    return Ok(EncodeOutput::new(result.data, ImageFormat::Png));
                }

                self.do_encode(&srgb, w, h, crate::encode::ColorType::Rgba)
            }
            SampleLayout::GRAYF32 => {
                let src = contiguous_bytes(&pixels)?;
                let floats: &[f32] = bytemuck::cast_slice(&src);
                let mut srgb = vec![0u8; floats.len()];
                linear_to_srgb_u8_slice(floats, &mut srgb);
                self.do_encode(&srgb, w, h, crate::encode::ColorType::Grayscale)
            }
            SampleLayout::BGRA8 => {
                let raw = contiguous_bytes(&pixels)?;
                let rgba: Vec<u8> = raw
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .flat_map(|c| [c[2], c[1], c[0], c[3]])
                    .collect();
                self.do_encode(&rgba, w, h, crate::encode::ColorType::Rgba)
            }
            SampleLayout::RGBX8 => {
                // Padding byte 3 is undefined — strip to RGB.
                let raw = contiguous_bytes(&pixels)?;
                let rgb: Vec<u8> = raw
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .flat_map(|c| [c[0], c[1], c[2]])
                    .collect();
                self.do_encode(&rgb, w, h, crate::encode::ColorType::Rgb)
            }
            SampleLayout::BGRX8 => {
                // BGRA layout with padding byte 3 — strip to RGB via swap.
                let raw = contiguous_bytes(&pixels)?;
                let rgb: Vec<u8> = raw
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .flat_map(|c| [c[2], c[1], c[0]])
                    .collect();
                self.do_encode(&rgb, w, h, crate::encode::ColorType::Rgb)
            }
            _ => Err(at!(PngError::from(
                zencodec::UnsupportedOperation::PixelFormat
            ))),
        }
    }

    fn resolve_still(
        &mut self,
        width: u32,
        height: u32,
        format: &PixelFormat,
        known_height: bool,
    ) -> Result<(), At<PngError>> {
        self.config
            .validate_fidelity_layout(format.layout(), false)?;
        if known_height || !self.config.operating.is_adaptive() {
            let image = ImageCharacteristics::new(width, height, format.clone());
            self.config.config.compression =
                crate::Compression::Effort(self.config.native_effort(&image));
        }
        if known_height && self.config.config.min_effort_time_budget_ms() > 0 {
            let effective = self.config.config.effective_effort_for_image(
                width,
                height,
                format.layout().channels(),
            );
            self.config.config.compression = crate::Compression::Effort(effective);
        }
        Ok(())
    }

    fn requires_buffered_rows(&self) -> bool {
        let config = &self.config.config;
        let effort = config.compression.effort();
        let pixels = u64::from(self.canvas_width).saturating_mul(u64::from(self.canvas_height));
        let small_downcast_buffer = self.canvas_width > 0
            && self.canvas_height > 0
            && config.downcast != DowncastFlags::none()
            && ((effort == 1
                && pixels
                    <= config
                        .small_image_buffer_pixels()
                        .max(crate::encode::DEFAULT_SMALL_IMAGE_E1_BUFFER_PIXELS))
                || (effort == 0
                    && config.small_image_buffer_pixels() > 0
                    && pixels <= config.small_image_buffer_pixels()));
        self.config.has_checked_palette()
            || config.near_lossless_bits != 0
            || (self.canvas_height == 0 && self.config.operating.is_adaptive())
            || (config.decode_segments > 1 && effort != 0)
            || (config.downcast != DowncastFlags::default()
                && config.downcast != DowncastFlags::none())
            || small_downcast_buffer
    }

    /// The strip-streaming state when this encode qualifies for it (see
    /// `StripStreamingState`), with the PNG header already written.
    /// The row format strip streaming would compress, or `None` when this
    /// configuration or canvas cannot stream in strips at all.
    fn strip_format(
        &self,
        color_type: crate::encode::ColorType,
        bit_depth: crate::encode::BitDepth,
    ) -> Option<crate::encoder::RowFormat> {
        let config = &self.config.config;
        if self.canvas_height == 0
            || self.requires_buffered_rows()
            || config.downcast != crate::encode::DowncastFlags::none()
        {
            return None;
        }
        let ihdr_depth: u8 = match bit_depth {
            crate::encode::BitDepth::Eight => 8,
            crate::encode::BitDepth::Sixteen => 16,
        };
        Some(crate::encoder::RowFormat::from_png(
            color_type.to_png_byte(),
            ihdr_depth,
        ))
    }

    /// Strip workers as the one-shot path resolves them (limits' threading
    /// policy over the config).
    fn strip_threads(&self) -> usize {
        let threaded = self.config_with_threading();
        if threaded.parallel {
            match threaded.max_threads {
                0 => std::thread::available_parallelism().map_or(1, |t| t.get()),
                t => t,
            }
        } else {
            1
        }
    }

    /// What `strip_streaming_state` would build, without building it.
    fn strip_plan(
        &self,
        color_type: crate::encode::ColorType,
        bit_depth: crate::encode::BitDepth,
        row_bytes: usize,
        framing: crate::encoder::compress::StripFraming,
    ) -> Option<crate::encoder::compress::StripPlan> {
        let format = self.strip_format(color_type, bit_depth)?;
        crate::encoder::compress::StripStream::plan(
            self.config.config.compression.effort(),
            format,
            row_bytes,
            self.canvas_height as usize,
            self.strip_threads(),
            framing,
        )
    }

    fn strip_streaming_state(
        &self,
        color_type: crate::encode::ColorType,
        bit_depth: crate::encode::BitDepth,
        row_bytes: usize,
        bpp: usize,
        framing: crate::encoder::compress::StripFraming,
    ) -> Result<Option<StripStreamingState>, At<PngError>> {
        use crate::chunk::{PNG_SIGNATURE, write::write_chunk};
        let config = &self.config.config;
        let (w, h) = (self.canvas_width, self.canvas_height);
        let Some(format) = self.strip_format(color_type, bit_depth) else {
            return Ok(None);
        };
        debug_assert_eq!(format.bpp, bpp);
        let ihdr_depth: u8 = match bit_depth {
            crate::encode::BitDepth::Eight => 8,
            crate::encode::BitDepth::Sixteen => 16,
        };
        let threads = self.strip_threads();
        let Some(stream) = crate::encoder::compress::StripStream::new(
            config.compression.effort(),
            format,
            config.preserve_transparent_rgb,
            row_bytes,
            h as usize,
            threads,
            self.stop.clone(),
            framing,
        ) else {
            return Ok(None);
        };
        // The same pre-flight checks as the buffered path's finish().
        if let Some(ref limits) = self.limits {
            limits
                .check_dimensions(w, h)
                .map_err(|e| at!(PngError::LimitExceeded(e)))?;
        }
        let effective_meta = apply_encode_policy(
            self.metadata.as_ref(),
            self.policy.as_ref(),
            Some(color_type.channels()),
            self.config.config.cicp,
        )?;
        let write_meta = crate::encode::png_write_meta(effective_meta.as_ref(), config)?;
        let mut output = Vec::new();
        output.extend_from_slice(&PNG_SIGNATURE);
        let mut ihdr = [0u8; 13];
        ihdr[0..4].copy_from_slice(&w.to_be_bytes());
        ihdr[4..8].copy_from_slice(&h.to_be_bytes());
        ihdr[8] = ihdr_depth;
        ihdr[9] = color_type.to_png_byte();
        write_chunk(&mut output, b"IHDR", &ihdr);
        crate::encoder::write_all_metadata(&mut output, &write_meta)?;
        let idat_len_pos = output.len();
        if framing == crate::encoder::compress::StripFraming::Continuous {
            output.extend_from_slice(&[0, 0, 0, 0]);
            output.extend_from_slice(b"IDAT");
            output.extend_from_slice(&stream.zlib_header());
        }
        Ok(Some(StripStreamingState {
            output,
            idat_len_pos,
            framing,
            stream,
            pending: Vec::new(),
            row_bytes,
            rows_pushed: 0,
            tail: crate::encoder::tail_ancillary_bytes(&write_meta),
        }))
    }

    /// The file's remaining bytes (all of it unless `begin` streamed some),
    /// after the output-size limit over the whole file.
    fn finish_output(&self, mut data: Vec<u8>) -> Result<EncodeOutput, At<PngError>> {
        if let Some(ref limits) = self.limits {
            limits
                .check_output_size(self.emitted + data.len() as u64)
                .map_err(|e| at!(PngError::LimitExceeded(e)))?;
        }
        data.drain(..self.sent);
        Ok(EncodeOutput::new(data, ImageFormat::Png))
    }

    /// Planning and startup each own a fresh encoder. Both resolve the full
    /// declaration before startup can expose bytes. PNG is append-only for
    /// either destination access mode.
    fn prepare_rows(
        &mut self,
        declaration: &EncodeDeclaration,
    ) -> Result<zencodec::encode::OutputTiming, At<PngError>> {
        use crate::encoder::compress::StripFraming;
        use zencodec::encode::OutputTiming;
        let (width, height) = (declaration.width, declaration.height);
        if self.declared.is_some() {
            return Err(at!(PngError::InvalidState("begin called twice".into())));
        }
        if self.streaming.is_some() {
            return Err(at!(PngError::InvalidState("begin after push_rows".into())));
        }
        if let Some(ref stop) = self.stop {
            enough::Stop::check(stop).map_err(|e| at!(PngError::from(e)))?;
        }
        if width == 0
            || height == 0
            || (self.canvas_width != 0 && self.canvas_width != width)
            || (self.canvas_height != 0 && self.canvas_height != height)
        {
            return Err(at!(PngError::InvalidState(alloc::format!(
                "begin: {width}x{height} does not match the canvas {}x{}",
                self.canvas_width,
                self.canvas_height
            ))));
        }
        self.canvas_width = width;
        self.canvas_height = height;
        self.bind_declaration(declaration)?;
        let descriptor = &declaration.pixel_format;
        let (color_type, bit_depth) = pixel_format_to_png(descriptor.layout())
            .ok_or_else(|| at!(PngError::from(zencodec::UnsupportedOperation::PixelFormat)))?;
        let bpp = usize::from(color_type.channels())
            * match bit_depth {
                crate::encode::BitDepth::Eight => 1,
                crate::encode::BitDepth::Sixteen => 2,
            };
        self.check_encode_limits(width, height, bpp as u64)?;
        // Colour and metadata refusals surface now, as a one-shot encode
        // reports them, not at finish.
        let effective_meta = apply_encode_policy(
            self.metadata.as_ref(),
            self.policy.as_ref(),
            Some(color_type.channels()),
            self.config.config.cicp,
        )?;
        crate::encode::png_write_meta(effective_meta.as_ref(), &self.config.config)?;
        let row_bytes = width as usize * bpp;
        Ok(if self.requires_buffered_rows() {
            OutputTiming::AT_FINISH
        } else if self.config.config.compression.effort() == 0 {
            OutputTiming::streaming(0)
        } else {
            match self.strip_plan(
                color_type,
                bit_depth,
                row_bytes,
                StripFraming::ChunkPerStrip,
            ) {
                Some(plan) => OutputTiming::streaming(plan.lag_rows()),
                None => OutputTiming::AT_FINISH,
            }
        })
    }

    fn begin_inner(
        &mut self,
        declaration: &EncodeDeclaration,
    ) -> Result<zencodec::encode::OutputTiming, At<PngError>> {
        use crate::encoder::compress::StripFraming;
        use zencodec::encode::OutputTiming;
        let planned = self.prepare_rows(declaration)?;
        self.start_rows(
            &declaration.pixel_format,
            declaration.width,
            declaration.height,
            StripFraming::ChunkPerStrip,
        )?;
        self.declared = Some(declaration.clone());
        let timing = match self.streaming.as_ref() {
            Some(StreamingMode::TrueStreaming(_)) => OutputTiming::streaming(0),
            Some(StreamingMode::Strips(st)) if st.framing == StripFraming::ChunkPerStrip => {
                OutputTiming::streaming(st.stream.lag_rows())
            }
            _ => OutputTiming::AT_FINISH,
        };
        // The constructed row mode must be the planned one before any byte
        // is handed out.
        if timing != planned {
            return Err(at!(PngError::Internal(
                zencodec::errors::InternalKind::Bug,
                alloc::format!("the row encoder reports {timing:?} but was planned as {planned:?}"),
            )));
        }
        if let Some(StreamingMode::TrueStreaming(st)) = self.streaming.as_mut() {
            st.stream_output();
        }
        self.stream_out = timing.streams();
        self.check_streamed_output(0)?;
        Ok(timing)
    }

    /// Dimension and calibrated peak-memory limits, as the one-shot encode
    /// checks them (fixed overhead + input buffer + the effort-dependent
    /// working set, `heuristics::ENCODE_BPP_ANCHORS`).
    fn check_encode_limits(&self, w: u32, h: u32, bpp: u64) -> Result<(), At<PngError>> {
        let Some(ref limits) = self.limits else {
            return Ok(());
        };
        limits
            .check_dimensions(w, h)
            .map_err(|e| at!(PngError::LimitExceeded(e)))?;
        let effort = self.config.config.compression.effort();
        let estimated_mem = crate::heuristics::estimate_encode(w, h, bpp as u8, effort)
            .map_or(u64::MAX, |e| e.peak_memory_bytes);
        limits
            .check_memory(estimated_mem)
            .map_err(|e| at!(PngError::LimitExceeded(e)))
    }

    /// With streaming output, the output-size limit over everything written
    /// so far (handed out or pending) plus `more`.
    fn check_streamed_output(&self, more: usize) -> Result<(), At<PngError>> {
        let Some(ref limits) = self.limits else {
            return Ok(());
        };
        let buffered = match &self.streaming {
            Some(StreamingMode::TrueStreaming(st)) => st.output.len(),
            Some(StreamingMode::Strips(st)) => st.output.len(),
            _ => 0,
        };
        let total = self.emitted + (buffered + more) as u64;
        limits
            .check_output_size(total)
            .map_err(|e| at!(PngError::LimitExceeded(e)))
    }

    /// Choose the row mode for an image `w` wide (and `canvas_height` tall,
    /// when known) whose rows arrive in `descriptor`; `h` is the first
    /// push's row count.
    fn start_rows(
        &mut self,
        descriptor: &PixelFormat,
        w: u32,
        h: u32,
        framing: crate::encoder::compress::StripFraming,
    ) -> Result<(), At<PngError>> {
        let (color_type, bit_depth) = pixel_format_to_png(descriptor.layout())
            .ok_or_else(|| at!(PngError::from(zencodec::UnsupportedOperation::PixelFormat)))?;

        // Infer width from first push if not set via with_canvas_size
        if self.canvas_width == 0 {
            self.canvas_width = w;
        }

        let channels: usize = match color_type {
            crate::encode::ColorType::Grayscale => 1,
            crate::encode::ColorType::Rgb => 3,
            crate::encode::ColorType::GrayscaleAlpha => 2,
            crate::encode::ColorType::Rgba => 4,
        };
        let depth_bytes: usize = match bit_depth {
            crate::encode::BitDepth::Eight => 1,
            crate::encode::BitDepth::Sixteen => 2,
        };
        let row_bytes = self.canvas_width as usize * channels * depth_bytes;
        let effort = self.config.config.compression.effort();

        let bpp = channels * depth_bytes;
        let buffered = self.requires_buffered_rows();
        if !buffered && effort == 0 && self.canvas_height > 0 {
            // True streaming: write PNG header and IDAT incrementally.
            // `begin` streams the output (one chunk per strip for strip
            // modes); rows pushed without it produce the file at `finish`.
            let streams_output = framing == crate::encoder::compress::StripFraming::ChunkPerStrip;
            self.streaming = Some(StreamingMode::TrueStreaming(TrueStreamingState::new(
                self.canvas_width,
                self.canvas_height,
                color_type,
                bit_depth,
                row_bytes,
                self.metadata.as_ref(),
                self.policy.as_ref(),
                &self.config.config,
                streams_output,
            )?));
        } else if let Some(state) =
            self.strip_streaming_state(color_type, bit_depth, row_bytes, bpp, framing)?
        {
            self.streaming = Some(StreamingMode::Strips(Box::new(state)));
        } else if !buffered && effort == 1 && self.canvas_height > 0 {
            // Pre-filtered streaming: filter rows on arrival, compress in finish().
            self.streaming = Some(StreamingMode::PreFiltered(PreFilteredState::new(
                self.canvas_width,
                self.canvas_height,
                color_type,
                bit_depth,
                row_bytes,
                bpp,
                self.metadata.as_ref(),
                self.policy.as_ref(),
                &self.config.config,
            )?));
        } else {
            // Buffered: accumulate pixel data, encode in finish().
            let capacity = if self.canvas_height > 0 {
                row_bytes * self.canvas_height as usize
            } else {
                row_bytes * h as usize
            };
            self.streaming = Some(StreamingMode::Buffered(BufferedStreamingState {
                pixel_data: Vec::with_capacity(capacity),
                color_type,
                bit_depth,
                row_bytes,
                rows_pushed: 0,
            }));
        }
        Ok(())
    }

    fn push_rows_inner(&mut self, rows: PixelView<'_>) -> Result<(), At<PngError>> {
        use linear_srgb::default::{linear_to_srgb_u8_rgba_slice, linear_to_srgb_u8_slice};
        use zenpixels::SampleLayout;

        let w = rows.width();
        let h = rows.height();

        if h == 0 {
            return Ok(());
        }

        // Initialize streaming state on first call.
        if self.streaming.is_none() {
            let mut declaration = declaration::from_view(&rows);
            declaration.height = self.canvas_height;
            self.bind_declaration(&declaration)?;
            self.start_rows(
                rows.format(),
                w,
                h,
                crate::encoder::compress::StripFraming::Continuous,
            )?;
            self.declared = Some(declaration);
        }
        if self
            .declared
            .as_ref()
            .is_some_and(|d| &d.pixel_format != rows.format())
        {
            return Err(at!(PngError::InvalidState(
                "push_rows: pixel format differs from the one declared at begin".into()
            )));
        }

        // Width must be consistent across calls.
        if w != self.canvas_width && self.canvas_width > 0 {
            return Err(at!(PngError::InvalidState(alloc::format!(
                "push_rows: width {} does not match canvas width {}",
                w,
                self.canvas_width
            ))));
        }

        let pushed = self.streaming.as_ref().unwrap().rows_pushed();
        if pushed
            .checked_add(h)
            .is_none_or(|next| self.canvas_height != 0 && next > self.canvas_height)
        {
            return Err(at!(PngError::InvalidState(alloc::format!(
                "push_rows: would exceed canvas height {} (already pushed {pushed}, pushing {h})",
                self.canvas_height
            ))));
        }
        self.validate_strip(&rows)?;
        let format = rows.format().layout();
        let mode = self.streaming.as_mut().unwrap();

        match mode {
            StreamingMode::Buffered(state) => {
                // Reserve all needed capacity in one shot — no per-row reallocs.
                state.pixel_data.reserve(state.row_bytes * h as usize);
                append_png_rows(
                    &rows,
                    state.row_bytes,
                    self.canvas_width,
                    &mut state.pixel_data,
                )?;
                state.rows_pushed += h;
            }
            StreamingMode::Strips(state) => {
                let cancel: &dyn enough::Stop = match self.stop {
                    Some(ref s) => s as &dyn enough::Stop,
                    None => &how_far::NoPulse,
                };
                state.pending.clear();
                append_png_rows(
                    &rows,
                    state.row_bytes,
                    self.canvas_width,
                    &mut state.pending,
                )?;
                for row in state.pending.chunks_exact(state.row_bytes) {
                    state.stream.push_row(row, &mut state.output, cancel)?;
                }
                state.rows_pushed += h;
            }
            StreamingMode::TrueStreaming(state) => {
                for y in 0..h {
                    let src = rows.row(y);
                    // Convert source pixels into PNG byte order, then write
                    // as a stored DEFLATE row. convert_buf is reused per row.
                    match format {
                        SampleLayout::RGB8
                        | SampleLayout::RGBA8
                        | SampleLayout::GRAY8
                        | SampleLayout::GRAYA8 => {
                            state.push_raw_row(&src[..state.row_bytes]);
                        }
                        SampleLayout::RGB16
                        | SampleLayout::RGBA16
                        | SampleLayout::GRAY16
                        | SampleLayout::GRAYA16 => {
                            let samples: &[u16] = bytemuck::cast_slice(&src[..state.row_bytes]);
                            for (i, &val) in samples.iter().enumerate() {
                                let be = val.to_be_bytes();
                                state.convert_buf[i * 2] = be[0];
                                state.convert_buf[i * 2 + 1] = be[1];
                            }
                            state.push_converted_row();
                        }
                        SampleLayout::RGBF32 | SampleLayout::GRAYF32 => {
                            let floats: &[f32] = bytemuck::cast_slice(src);
                            linear_to_srgb_u8_slice(floats, &mut state.convert_buf);
                            state.push_converted_row();
                        }
                        SampleLayout::RGBAF32 => {
                            let floats: &[f32] = bytemuck::cast_slice(src);
                            linear_to_srgb_u8_rgba_slice(floats, &mut state.convert_buf);
                            state.push_converted_row();
                        }
                        SampleLayout::BGRA8 => {
                            for (i, c) in src.as_chunks::<4>().0.iter().enumerate() {
                                state.convert_buf[i * 4] = c[2];
                                state.convert_buf[i * 4 + 1] = c[1];
                                state.convert_buf[i * 4 + 2] = c[0];
                                state.convert_buf[i * 4 + 3] = c[3];
                            }
                            state.push_converted_row();
                        }
                        SampleLayout::RGBX8 => {
                            let row_pixels = self.canvas_width as usize;
                            for (i, c) in src.as_chunks::<4>().0.iter().enumerate().take(row_pixels)
                            {
                                state.convert_buf[i * 3] = c[0];
                                state.convert_buf[i * 3 + 1] = c[1];
                                state.convert_buf[i * 3 + 2] = c[2];
                            }
                            state.push_converted_row();
                        }
                        SampleLayout::BGRX8 => {
                            let row_pixels = self.canvas_width as usize;
                            for (i, c) in src.as_chunks::<4>().0.iter().enumerate().take(row_pixels)
                            {
                                state.convert_buf[i * 3] = c[2];
                                state.convert_buf[i * 3 + 1] = c[1];
                                state.convert_buf[i * 3 + 2] = c[0];
                            }
                            state.push_converted_row();
                        }
                        _ => {
                            return Err(at!(PngError::from(
                                zencodec::UnsupportedOperation::PixelFormat
                            )));
                        }
                    }
                }
            }
            StreamingMode::PreFiltered(state) => {
                for y in 0..h {
                    let src = rows.row(y);
                    match format {
                        SampleLayout::RGB8
                        | SampleLayout::RGBA8
                        | SampleLayout::GRAY8
                        | SampleLayout::GRAYA8 => {
                            state.push_raw_row(&src[..state.row_bytes]);
                        }
                        SampleLayout::RGB16
                        | SampleLayout::RGBA16
                        | SampleLayout::GRAY16
                        | SampleLayout::GRAYA16 => {
                            let samples: &[u16] = bytemuck::cast_slice(&src[..state.row_bytes]);
                            for (i, &val) in samples.iter().enumerate() {
                                let be = val.to_be_bytes();
                                state.convert_buf[i * 2] = be[0];
                                state.convert_buf[i * 2 + 1] = be[1];
                            }
                            state.push_converted_row();
                        }
                        SampleLayout::RGBF32 | SampleLayout::GRAYF32 => {
                            let floats: &[f32] = bytemuck::cast_slice(src);
                            linear_to_srgb_u8_slice(floats, &mut state.convert_buf);
                            state.push_converted_row();
                        }
                        SampleLayout::RGBAF32 => {
                            let floats: &[f32] = bytemuck::cast_slice(src);
                            linear_to_srgb_u8_rgba_slice(floats, &mut state.convert_buf);
                            state.push_converted_row();
                        }
                        SampleLayout::BGRA8 => {
                            for (i, c) in src.as_chunks::<4>().0.iter().enumerate() {
                                state.convert_buf[i * 4] = c[2];
                                state.convert_buf[i * 4 + 1] = c[1];
                                state.convert_buf[i * 4 + 2] = c[0];
                                state.convert_buf[i * 4 + 3] = c[3];
                            }
                            state.push_converted_row();
                        }
                        SampleLayout::RGBX8 => {
                            let row_pixels = self.canvas_width as usize;
                            for (i, c) in src.as_chunks::<4>().0.iter().enumerate().take(row_pixels)
                            {
                                state.convert_buf[i * 3] = c[0];
                                state.convert_buf[i * 3 + 1] = c[1];
                                state.convert_buf[i * 3 + 2] = c[2];
                            }
                            state.push_converted_row();
                        }
                        SampleLayout::BGRX8 => {
                            let row_pixels = self.canvas_width as usize;
                            for (i, c) in src.as_chunks::<4>().0.iter().enumerate().take(row_pixels)
                            {
                                state.convert_buf[i * 3] = c[2];
                                state.convert_buf[i * 3 + 1] = c[1];
                                state.convert_buf[i * 3 + 2] = c[0];
                            }
                            state.push_converted_row();
                        }
                        _ => {
                            return Err(at!(PngError::from(
                                zencodec::UnsupportedOperation::PixelFormat
                            )));
                        }
                    }
                }
            }
        }
        if self.stream_out {
            self.check_streamed_output(0)?;
        }
        if let Some(ref stop) = self.stop {
            if matches!(self.streaming, Some(StreamingMode::Buffered(_))) {
                // Buffered encodes run `Stages::define` in `finish_inner`;
                // avoid advancing on the root pulse beforehand (`AlreadyInUse`).
                enough::Stop::check(stop).map_err(|e| at!(PngError::from(e)))?;
            } else {
                how_far::ProgressExt::step(stop, u64::from(h))
                    .map_err(|e| at!(PngError::from(e)))?;
            }
        }
        Ok(())
    }

    fn finish_inner(mut self) -> Result<EncodeOutput, At<PngError>> {
        let mode = self.streaming.take().ok_or_else(|| {
            at!(PngError::InvalidState(
                "finish() called without any push_rows() calls".into()
            ))
        })?;

        let pushed = mode.rows_pushed();
        if self.canvas_height != 0 && pushed != self.canvas_height {
            return Err(at!(PngError::InvalidState(alloc::format!(
                "finish: received {pushed} rows, declared {}",
                self.canvas_height
            ))));
        }
        match mode {
            StreamingMode::Buffered(state) => {
                let h = state.rows_pushed;
                let w = self.canvas_width;

                if w == 0 || h == 0 {
                    return Err(at!(PngError::InvalidState("no pixel data pushed".into())));
                }

                // Validate total data size. `pixel_data` is accumulated entirely
                // by our own `push_rows` (never caller-supplied directly), so a
                // mismatch here is a broken invariant in our own accounting, not
                // a caller-request fault.
                let expected = state.row_bytes * h as usize;
                if state.pixel_data.len() != expected {
                    return Err(at!(PngError::Internal(
                        zencodec::errors::InternalKind::Bug,
                        alloc::format!(
                            "finish: pixel data size {} does not match expected {} ({}×{} rows)",
                            state.pixel_data.len(),
                            expected,
                            state.row_bytes,
                            h
                        )
                    )));
                }

                if self.config.operating.is_adaptive() {
                    let descriptor = self
                        .declared
                        .as_ref()
                        .expect("started with a descriptor")
                        .pixel_format
                        .clone();
                    self.resolve_still(w, h, &descriptor, true)?;
                }
                self.do_encode_with_depth(
                    &state.pixel_data,
                    w,
                    h,
                    state.color_type,
                    state.bit_depth,
                )
            }
            StreamingMode::Strips(mut state) => {
                state.stream.finish(&mut state.output)?;
                if state.framing == crate::encoder::compress::StripFraming::Continuous {
                    let idat_len = state.output.len() - state.idat_len_pos - 8;
                    let len = u32::try_from(idat_len).map_err(|_| {
                        at!(PngError::LimitExceeded(
                            zencodec::LimitExceeded::OutputSize {
                                actual: idat_len as u64,
                                max: u32::MAX as u64,
                            }
                        ))
                    })?;
                    state.output[state.idat_len_pos..state.idat_len_pos + 4]
                        .copy_from_slice(&len.to_be_bytes());
                    let crc = zenflate::crc32(0, &state.output[state.idat_len_pos + 4..]);
                    state.output.extend_from_slice(&crc.to_be_bytes());
                }
                state.output.extend_from_slice(&state.tail);
                crate::chunk::write::write_chunk(&mut state.output, b"IEND", &[]);
                self.finish_output(state.output)
            }
            StreamingMode::TrueStreaming(state) => {
                let data = state.finish();
                self.finish_output(data)
            }
            StreamingMode::PreFiltered(state) => {
                let pulse: &dyn how_far::Pulse = match self.stop {
                    Some(ref s) => s,
                    None => &how_far::NoPulse,
                };
                let data = state.finish(pulse)?;
                if let Some(ref limits) = self.limits {
                    limits
                        .check_output_size(data.len() as u64)
                        .map_err(|e| at!(PngError::LimitExceeded(e)))?;
                }
                Ok(EncodeOutput::new(data, ImageFormat::Png))
            }
        }
    }
}

// ── PngAnimationFrameEncoder ──────────────────────────────────────────────

/// The sample layout an accumulated APNG frame is packed in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FrameLayout {
    /// 3 bytes/px: input layouts that cannot carry transparency are stored
    /// directly as RGB, so an all-opaque animation converts zero frames.
    Rgb8,
    /// 4 bytes/px: alpha-capable input stays RGBA.
    Rgba8,
    /// 8 bytes/px: 16-bit input is stored as big-endian RGBA16 (the only
    /// written layout for 16-bit APNG).
    Rgba16,
}

/// Accumulated frame data for APNG encoding.
struct AccumulatedFrame {
    /// Canvas-sized pixels packed in `layout`.
    pixels: Vec<u8>,
    layout: FrameLayout,
    /// The stored pixels carry no sub-maximum alpha sample. For `Rgba16` it
    /// is informational only: 16-bit APNG always writes RGBA16.
    opaque: bool,
    delay_num: u16,
    delay_den: u16,
}

/// APNG frame-by-frame encoder implementing [`AnimationFrameEncoder`](zencodec::encode::AnimationFrameEncoder).
///
/// Accumulates canvas-sized RGBA8/16 frames, then encodes them all on [`finish()`](zencodec::encode::AnimationFrameEncoder::finish).
pub struct PngAnimationFrameEncoder {
    metadata_requirement: Option<Metadata>,
    discard_icc: bool,
    frames: Vec<AccumulatedFrame>,
    canvas_width: u32,
    canvas_height: u32,
    config: crate::encode::EncodeConfig,
    adaptive_effort: Option<f32>,
    metadata: Option<Metadata>,
    loop_count: u32,
    /// In-progress frame being built row-by-row.
    building_frame: Option<BuildingFrame>,
    /// Resource limits for frame accumulation.
    limits: Option<ResourceLimits>,
    /// Cumulative pixel data size across all accumulated frames.
    cumulative_pixel_bytes: u64,
    /// Cumulative pixel count across all pushed frames.
    cumulative_pixels: u64,
    /// Cumulative animation duration in milliseconds across all pushed frames.
    cumulative_duration_ms: u64,
    stop: Option<zencodec::SharedPulse>,
    frame_descriptor: Option<PixelFormat>,
    policy: Option<zencodec::encode::EncodePolicy>,
    /// `begin` succeeded.
    begun: bool,
    /// The frame count `begin` declared, binding on `finish`.
    declared_frames: Option<u32>,
    /// Frame-at-a-time output, when `begin` chose it.
    streaming: Option<ApngStreaming>,
    /// A pushed frame's pixel format can carry transparency. When none can,
    /// the frames are RGB data and writing RGB is no downcast, whatever
    /// `DowncastFlags::rgba_to_rgb` says (the streaming path decides the
    /// same way from `begin`'s descriptor).
    transparent_input: bool,
}

/// Streaming APNG output: each frame is written when it is pushed, against
/// the one before it, so its bytes are final at once.
struct ApngStreaming {
    width: u32,
    height: u32,
    descriptor: PixelFormat,
    frame_count: u32,
    pushed: u32,
    /// Write RGB8 (every frame is opaque by its descriptor).
    opaque: bool,
    bit_depth: u8,
    /// Started with the first frame, whose colour context completes the
    /// metadata.
    writer: Option<crate::encoder::apng::ApngStreamWriter>,
    /// The resolved metadata, for the chunks after the last frame.
    metadata: Option<Metadata>,
    out: zencodec::encode::OutputBuffer,
}

/// Whether a frame descriptor can be packed for APNG (as `pixels_to_rgba`
/// does), and whether its alpha channel can carry transparency.
fn apng_descriptor(desc: &PixelFormat) -> Option<bool> {
    use zenpixels::{AlphaMode, ChannelOrder, SampleType, SignalRange};
    if !matches!(desc.layout().sample(), SampleType::U8 | SampleType::U16)
        || matches!(
            desc.color().alpha(),
            AlphaMode::Premultiplied | AlphaMode::Undefined
        )
        || matches!(
            desc.color(),
            ColorSpace::Rgb {
                range: SignalRange::Narrow,
                ..
            } | ColorSpace::RgbCustom {
                range: SignalRange::Narrow,
                ..
            } | ColorSpace::Gray {
                range: SignalRange::Narrow,
                ..
            }
        )
    {
        return None;
    }
    match desc.layout().order() {
        ChannelOrder::Gray | ChannelOrder::Rgb => Some(false),
        ChannelOrder::GrayAlpha | ChannelOrder::Rgba | ChannelOrder::Bgra => {
            Some(desc.color().alpha() != AlphaMode::Opaque)
        }
        _ => None,
    }
}

/// Combine an optional job pulse and optional per-call pulse while preserving
/// progress reporting on whichever pulse reports (preferring the per-call pulse
/// when both report) and checking cancellation on both.
enum CombinedPulse<'a> {
    None,
    One(&'a dyn how_far::Pulse),
    Both(how_far::WithStop<'a>),
}

impl<'a> CombinedPulse<'a> {
    fn new(job: Option<&'a zencodec::SharedPulse>, call: Option<&'a dyn how_far::Pulse>) -> Self {
        match (job, call) {
            (None, None) => Self::None,
            (Some(j), None) => Self::One(j),
            (None, Some(c)) => Self::One(c),
            (Some(j), Some(c)) => {
                if c.may_report() || !how_far::Report::may_report(j) {
                    Self::Both(how_far::WithStop::borrowed(c, j))
                } else {
                    Self::Both(how_far::WithStop::borrowed(j, c))
                }
            }
        }
    }

    fn as_pulse(&self) -> &dyn how_far::Pulse {
        match self {
            Self::None => &how_far::NoPulse,
            Self::One(p) => *p,
            Self::Both(w) => w,
        }
    }
}

/// State for row-by-row frame construction.
struct BuildingFrame {
    pixels: Vec<u8>,
    duration_ms: u32,
    rows_pushed: u32,
}

impl PngAnimationFrameEncoder {
    fn new(
        config: crate::encode::EncodeConfig,
        canvas_width: u32,
        canvas_height: u32,
        metadata: Option<Metadata>,
    ) -> Self {
        Self {
            metadata_requirement: None,
            discard_icc: false,
            frames: Vec::new(),
            canvas_width,
            canvas_height,
            config,
            adaptive_effort: None,
            metadata,
            loop_count: 0,
            building_frame: None,
            limits: None,
            cumulative_pixel_bytes: 0,
            cumulative_pixels: 0,
            cumulative_duration_ms: 0,
            stop: None,
            frame_descriptor: None,
            transparent_input: false,
            policy: None,
            begun: false,
            declared_frames: None,
            streaming: None,
        }
    }

    fn capture_first_frame(&mut self, pixels: &PixelView<'_>) -> Result<(), At<PngError>> {
        let spec = pixels.format();
        let stored = PngEncoder::stored_color(spec)?;
        if matches!(stored, StoredColor::Icc(_)) && spec.layout().order().is_gray_family() {
            return Err(at!(PngError::InvalidInput(
                "the APNG encoder needs RGB frames to embed an ICC profile".into()
            )));
        }
        PngEncoder::bind_origin(pixels, &mut self.config, &mut self.metadata)?;
        PngEncoder::bind_png_color(spec, &mut self.config, &mut self.metadata)?;
        // Keep the animation adapter's explicit sRGB cICP when the job
        // didn't already choose another carrier.
        if let StoredColor::Cicp(cicp) = stored
            && self.config.cicp.is_none()
            && self.config.srgb_intent.is_none()
            && self
                .metadata
                .as_ref()
                .is_none_or(|m| m.icc_profile.is_none() && m.cicp.is_none())
        {
            self.config.cicp = Some(cicp);
        }
        self.frame_descriptor = Some(spec.clone());
        Ok(())
    }

    /// Write a frame of a streaming encode.
    fn push_streamed_frame(
        &mut self,
        pixels: &PixelView<'_>,
        delay_num: u16,
        delay_den: u16,
        cancel: &dyn enough::Stop,
    ) -> Result<(), At<PngError>> {
        let st = self.streaming.as_ref().expect("streaming");
        if (pixels.width(), pixels.height(), pixels.format())
            != (st.width, st.height, &st.descriptor)
        {
            return Err(at!(PngError::InvalidInput(
                "APNG frame differs from the canvas and descriptor declared at begin".into()
            )));
        }
        if st.pushed == st.frame_count {
            return Err(at!(PngError::InvalidInput(alloc::format!(
                "more than the {} APNG frames declared at begin",
                st.frame_count
            ))));
        }
        let frame_pixels = u64::from(st.width).saturating_mul(u64::from(st.height));
        let new_total_pixels = self.cumulative_pixels.saturating_add(frame_pixels);
        let new_duration_ms = self
            .cumulative_duration_ms
            .saturating_add(apng_delay_ms(delay_num, delay_den));
        if let Some(ref limits) = self.limits {
            limits
                .check_frames(st.pushed.saturating_add(1))
                .map_err(|e| at!(PngError::LimitExceeded(e)))?;
            limits
                .check_total_pixels(new_total_pixels)
                .map_err(|e| at!(PngError::LimitExceeded(e)))?;
            limits
                .check_animation_ms(new_duration_ms)
                .map_err(|e| at!(PngError::LimitExceeded(e)))?;
        }
        let want = if st.bit_depth == 16 {
            FrameLayout::Rgba16
        } else if st.opaque {
            FrameLayout::Rgb8
        } else {
            FrameLayout::Rgba8
        };
        let (curr, _opaque) = Self::pack_frame_to(pixels, want, cancel)?;
        if st.writer.is_none() {
            self.capture_first_frame(pixels)?;
            if let Some(required) = &self.metadata_requirement {
                check_required_metadata(
                    required,
                    self.metadata.as_ref(),
                    &self.config,
                    self.discard_icc,
                )?;
            }
            let metadata = apply_encode_policy(
                self.metadata.as_ref(),
                self.policy.as_ref(),
                Some(4),
                self.config.cicp,
            )?;
            if let Some(required) = &self.metadata_requirement {
                check_required_metadata(
                    required,
                    metadata.as_ref(),
                    &self.config,
                    self.discard_icc,
                )?;
            }
            let (config, loop_count) = (&self.config, self.loop_count);
            let st = self.streaming.as_mut().expect("streaming");
            let write_meta = crate::encode::apng_write_meta(config, metadata.as_ref());
            st.writer = Some(crate::encoder::apng::ApngStreamWriter::start(
                st.out.vec_mut(),
                st.width,
                st.height,
                st.bit_depth,
                st.opaque,
                &write_meta,
                st.frame_count,
                loop_count,
                config.compression.effort(),
                config.preserve_transparent_rgb,
            )?);
            st.metadata = metadata;
        }
        let st = self.streaming.as_mut().expect("streaming");
        let writer = st.writer.as_mut().expect("started above");
        writer.push_frame(
            st.out.vec_mut(),
            curr,
            delay_num,
            delay_den,
            cancel,
            self.config.compression_deadline(),
        )?;
        st.pushed += 1;
        let emitted_total = st.out.total();
        self.cumulative_pixels = new_total_pixels;
        self.cumulative_duration_ms = new_duration_ms;
        if let Some(limits) = &self.limits {
            limits
                .check_output_size(emitted_total)
                .map_err(|e| at!(PngError::LimitExceeded(e)))?;
        }
        Ok(())
    }

    /// Finish a streaming encode: the chunks after the last frame, and the
    /// bytes not yet handed out.
    fn finish_streamed(self) -> Result<EncodeOutput, At<PngError>> {
        let mut st = self.streaming.expect("streaming");
        if st.pushed != st.frame_count {
            return Err(at!(PngError::InvalidState(alloc::format!(
                "finish: {} APNG frames pushed, {} declared at begin",
                st.pushed,
                st.frame_count
            ))));
        }
        let writer = st.writer.take().ok_or_else(|| {
            at!(PngError::InvalidState(
                "APNG frame encoder: no frames pushed".into()
            ))
        })?;
        let write_meta = crate::encode::apng_write_meta(&self.config, st.metadata.as_ref());
        writer.finish(st.out.vec_mut(), &write_meta);
        if let Some(limits) = &self.limits {
            limits
                .check_output_size(st.out.total())
                .map_err(|e| at!(PngError::LimitExceeded(e)))?;
        }
        Ok(EncodeOutput::new(st.out.into_remaining(), ImageFormat::Png))
    }

    /// Pack a frame into `want`, the layout it is stored or written in.
    ///
    /// Returns the packed pixels and whether they carry any sub-maximum
    /// alpha sample. The bytes are what widening to RGBA then dropping the
    /// alpha to RGB produced before: an alpha-capable source keeps its
    /// samples, a descriptor whose alpha is `Opaque` contributes 255.
    fn pack_frame_to(
        pixels: &PixelView<'_>,
        want: FrameLayout,
        stop: &dyn enough::Stop,
    ) -> Result<(Vec<u8>, bool), At<PngError>> {
        use zenpixels::{AlphaMode, ChannelOrder, SampleType, SignalRange};
        let desc = pixels.format();
        // The same admission rules `apng_descriptor` applies.
        if matches!(
            desc.color().alpha(),
            AlphaMode::Premultiplied | AlphaMode::Undefined
        ) || matches!(
            desc.color(),
            ColorSpace::Rgb {
                range: SignalRange::Narrow,
                ..
            } | ColorSpace::RgbCustom {
                range: SignalRange::Narrow,
                ..
            } | ColorSpace::Gray {
                range: SignalRange::Narrow,
                ..
            }
        ) {
            return Err(at!(PngError::from(
                zencodec::UnsupportedOperation::PixelFormat
            )));
        }
        let channels = match desc.layout().order() {
            ChannelOrder::Gray => 1,
            ChannelOrder::GrayAlpha => 2,
            ChannelOrder::Rgb => 3,
            ChannelOrder::Rgba | ChannelOrder::Bgra => 4,
            _ => {
                return Err(at!(PngError::from(
                    zencodec::UnsupportedOperation::PixelFormat
                )));
            }
        };
        let npixels = (pixels.width() as usize)
            .checked_mul(pixels.height() as usize)
            .ok_or_else(|| {
                at!(PngError::OutOfMemory(
                    "APNG frame exceeds address space".into()
                ))
            })?;
        match desc.layout().sample() {
            SampleType::U16 => Self::pack_rgba16(pixels, channels, npixels, stop),
            SampleType::U8 => Self::pack_u8(pixels, channels, npixels, want, stop),
            _ => Err(at!(PngError::from(
                zencodec::UnsupportedOperation::PixelFormat
            ))),
        }
    }

    /// 8-bit packing: widen or swizzle each row into `want`, folding the
    /// alpha byte down to an "all opaque" flag as it goes.
    fn pack_u8(
        pixels: &PixelView<'_>,
        channels: usize,
        npixels: usize,
        want: FrameLayout,
        stop: &dyn enough::Stop,
    ) -> Result<(Vec<u8>, bool), At<PngError>> {
        use zenpixels::{AlphaMode, ChannelOrder};
        let desc = pixels.format();
        let layout = desc.layout().order();
        let opaque_alpha = desc.color().alpha() == AlphaMode::Opaque;
        let w = pixels.width() as usize;
        let h = pixels.height();
        let h_us = h as usize;
        let out_bpp = match want {
            FrameLayout::Rgb8 => 3,
            FrameLayout::Rgba8 => 4,
            FrameLayout::Rgba16 => {
                return Err(at!(PngError::from(
                    zencodec::UnsupportedOperation::PixelFormat
                )));
            }
        };
        let out_len = npixels.checked_mul(out_bpp).ok_or_else(|| {
            at!(PngError::OutOfMemory(
                "APNG frame exceeds address space".into()
            ))
        })?;
        let in_row = w * channels;
        let out_row = w * out_bpp;
        let mut out = Vec::new();
        out.try_reserve_exact(out_len)
            .map_err(|e| at!(PngError::OutOfMemory(e.to_string())))?;
        let size_err = |e: garb::SizeError| at!(PngError::InvalidInput(e.to_string()));
        let mut all_opaque = true;
        match (layout, want) {
            // Layout-preserving paths copy.
            (ChannelOrder::Rgb, FrameLayout::Rgb8) | (ChannelOrder::Rgba, FrameLayout::Rgba8)
                if !opaque_alpha =>
            {
                for y in 0..h {
                    stop.check().map_err(|e| at!(PngError::from(e)))?;
                    let row = &pixels.row(y)[..in_row];
                    out.extend_from_slice(row);
                    if want == FrameLayout::Rgba8 && all_opaque {
                        all_opaque = all_alpha_opaque(row);
                    }
                }
            }
            // Forced-opaque RGBA input is stored as written RGBA8: copy, then
            // overwrite the alpha lane in one pass.
            (ChannelOrder::Rgba, FrameLayout::Rgba8) => {
                for y in 0..h {
                    stop.check().map_err(|e| at!(PngError::from(e)))?;
                    out.extend_from_slice(&pixels.row(y)[..in_row]);
                }
                garb::bytes::fill_alpha_rgba(&mut out).map_err(size_err)?;
            }
            // Swizzles and widening: reserve the whole frame, fill a row at a
            // time through garb's SIMD helpers.
            _ => {
                out.resize(out_len, 0);
                for y in 0..h_us {
                    stop.check().map_err(|e| at!(PngError::from(e)))?;
                    let row = &pixels.row(y as u32)[..in_row];
                    let dst = &mut out[y * out_row..(y + 1) * out_row];
                    match (layout, want) {
                        (ChannelOrder::Rgba, FrameLayout::Rgb8) => {
                            garb::bytes::rgba_to_rgb(row, dst).map_err(size_err)?;
                        }
                        (ChannelOrder::Bgra, FrameLayout::Rgb8) => {
                            garb::bytes::bgra_to_rgb(row, dst).map_err(size_err)?;
                        }
                        (ChannelOrder::Bgra, FrameLayout::Rgba8) => {
                            garb::bytes::rgba_to_bgra(row, dst).map_err(size_err)?;
                        }
                        (ChannelOrder::Rgb, FrameLayout::Rgba8) => {
                            garb::bytes::rgb_to_rgba(row, dst).map_err(size_err)?;
                        }
                        (ChannelOrder::Gray, FrameLayout::Rgba8) => {
                            garb::bytes::gray_to_rgba(row, dst).map_err(size_err)?;
                        }
                        (ChannelOrder::GrayAlpha, FrameLayout::Rgba8) => {
                            garb::bytes::gray_alpha_to_rgba(row, dst).map_err(size_err)?;
                        }
                        (ChannelOrder::Gray, FrameLayout::Rgb8) => {
                            for (o, &g) in dst.as_chunks_mut::<3>().0.iter_mut().zip(row.iter()) {
                                o.copy_from_slice(&[g, g, g]);
                            }
                        }
                        (ChannelOrder::GrayAlpha, FrameLayout::Rgb8) => {
                            for (o, ga) in dst
                                .as_chunks_mut::<3>()
                                .0
                                .iter_mut()
                                .zip(row.as_chunks::<2>().0.iter())
                            {
                                o.copy_from_slice(&[ga[0], ga[0], ga[0]]);
                            }
                        }
                        // Remaining (Bgra, Rgb8)-shaped cases were rejected
                        // by the descriptor check; only these pairs exist.
                        _ => {
                            return Err(at!(PngError::from(
                                zencodec::UnsupportedOperation::PixelFormat
                            )));
                        }
                    }
                }
                // A written alpha channel needs the forced-opaque lane and
                // the opacity scan; an RGB write needs neither.
                match (layout, want) {
                    (ChannelOrder::Bgra | ChannelOrder::Rgba, FrameLayout::Rgba8) => {
                        if opaque_alpha {
                            garb::bytes::fill_alpha_rgba(&mut out).map_err(size_err)?;
                        } else {
                            all_opaque = all_alpha_opaque(&out);
                        }
                    }
                    (ChannelOrder::GrayAlpha, FrameLayout::Rgba8) => {
                        all_opaque = all_alpha_opaque(&out);
                    }
                    _ => {}
                }
            }
        }
        Ok((out, all_opaque))
    }

    /// 16-bit input is packed as big-endian RGBA16 — the only layout 16-bit
    /// APNG writes.
    fn pack_rgba16(
        pixels: &PixelView<'_>,
        channels: usize,
        npixels: usize,
        stop: &dyn enough::Stop,
    ) -> Result<(Vec<u8>, bool), At<PngError>> {
        use zenpixels::{AlphaMode, ChannelOrder};
        let desc = pixels.format();
        let len = npixels.checked_mul(8).ok_or_else(|| {
            at!(PngError::OutOfMemory(
                "APNG frame exceeds address space".into()
            ))
        })?;
        let mut out = Vec::new();
        out.try_reserve_exact(len)
            .map_err(|e| at!(PngError::OutOfMemory(e.to_string())))?;
        let mut all_opaque = true;
        for y in 0..pixels.height() {
            stop.check().map_err(|e| at!(PngError::from(e)))?;
            for p in pixels.row(y).chunks_exact(channels * 2) {
                let sample = |c: usize| u16::from_ne_bytes([p[c * 2], p[c * 2 + 1]]);
                let mut rgba = match desc.layout().order() {
                    ChannelOrder::Gray => [sample(0), sample(0), sample(0), 65535],
                    ChannelOrder::GrayAlpha => [sample(0), sample(0), sample(0), sample(1)],
                    ChannelOrder::Rgb => [sample(0), sample(1), sample(2), 65535],
                    ChannelOrder::Rgba => [sample(0), sample(1), sample(2), sample(3)],
                    ChannelOrder::Bgra => [sample(2), sample(1), sample(0), sample(3)],
                    _ => unreachable!("layout checked in pack_frame_to"),
                };
                if desc.color().alpha() == AlphaMode::Opaque {
                    rgba[3] = 65535;
                }
                all_opaque &= rgba[3] == 65535;
                for value in rgba {
                    out.extend_from_slice(&value.to_be_bytes());
                }
            }
        }
        Ok((out, all_opaque))
    }
}

/// AND-fold every RGBA8 pixel's alpha byte: the fold stays 0xFF only when
/// every sample is 0xFF. Reads eight bytes at a time.
fn all_alpha_opaque(rgba8: &[u8]) -> bool {
    let (pairs, rem) = rgba8.as_chunks::<8>();
    let mut acc = !0u64;
    for pair in pairs {
        acc &= u64::from_ne_bytes(*pair);
    }
    // The alpha lanes sit at bit 24 and bit 56 of the fold.
    if acc & 0xFF00_0000_FF00_0000 != 0xFF00_0000_FF00_0000 {
        return false;
    }
    rem.as_chunks::<4>().0.iter().all(|px| px[3] == 0xFF)
}

impl zencodec::encode::AnimationFrameEncoder for PngAnimationFrameEncoder {
    type Error = At<CodecError>;

    fn reject(op: zencodec::UnsupportedOperation) -> At<CodecError> {
        PngError::from(op).into()
    }

    fn push_frame(
        &mut self,
        pixels: PixelView<'_>,
        duration: zencodec::animation::FrameDuration,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<zencodec::animation::FrameDuration, At<CodecError>> {
        self.push_frame_exact(pixels, duration, pulse)?;
        Ok(duration)
    }

    fn push_frame_exact(
        &mut self,
        pixels: PixelView<'_>,
        duration: zencodec::animation::FrameDuration,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), At<CodecError>> {
        let delay_num = u16::try_from(duration.numerator())
            .map_err(|_| Self::reject(zencodec::UnsupportedOperation::AnimationTiming))?;
        let delay_den = u16::try_from(duration.denominator())
            .map_err(|_| Self::reject(zencodec::UnsupportedOperation::AnimationTiming))?;
        let own = self.stop.clone();
        let combined = CombinedPulse::new(own.as_ref(), pulse);
        let active = combined.as_pulse();
        active
            .check()
            .map_err(|e| CodecError::of(at!(PngError::from(e))))?;
        if self.streaming.is_some() {
            self.push_streamed_frame(&pixels, delay_num, delay_den, active)
                .map_err(CodecError::of)?;
            how_far::ProgressExt::step(active, 1)
                .map_err(|e| CodecError::of(at!(PngError::from(e))))?;
            return Ok(());
        }
        if let Some(n) = self.declared_frames
            && self.frames.len() as u64 >= u64::from(n)
        {
            return Err(CodecError::of(at!(PngError::InvalidInput(alloc::format!(
                "more than the {n} APNG frames declared at begin"
            )))));
        }
        let (width, height) = (pixels.width(), pixels.height());
        let descriptor = pixels.format();
        if let Some(first) = &self.frame_descriptor
            && (first.layout().sample() != descriptor.layout().sample()
                || first.color().clone().with_alpha(AlphaMode::None)
                    != descriptor.color().clone().with_alpha(AlphaMode::None))
        {
            return Err(Self::reject(zencodec::UnsupportedOperation::PixelFormat));
        }
        let canvas_unset = self.canvas_width == 0 && self.canvas_height == 0;
        if width == 0
            || height == 0
            || (!canvas_unset && (width != self.canvas_width || height != self.canvas_height))
        {
            return Err(CodecError::of(at!(PngError::InvalidInput(
                "APNG frame dimensions must match its nonempty canvas".into()
            ))));
        }
        let new_count = u32::try_from(self.frames.len())
            .ok()
            .and_then(|n| n.checked_add(1))
            .ok_or_else(|| {
                CodecError::of(at!(PngError::InvalidInput("too many APNG frames".into())))
            })?;
        let new_cumulative = u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|n| {
                n.checked_mul(
                    if descriptor.layout().sample() == zenpixels::SampleType::U16 {
                        8
                    } else {
                        4
                    },
                )
            })
            .and_then(|n| n.checked_add(self.cumulative_pixel_bytes))
            .ok_or_else(|| {
                CodecError::of(at!(PngError::OutOfMemory(
                    "APNG frame accumulation overflow".into()
                )))
            })?;
        let frame_pixels = u64::from(width).saturating_mul(u64::from(height));
        let new_total_pixels = self.cumulative_pixels.saturating_add(frame_pixels);
        let new_duration_ms = self
            .cumulative_duration_ms
            .saturating_add(apng_delay_ms(delay_num, delay_den));
        // Admission checks precede frame allocation and state mutation.
        if let Some(ref limits) = self.limits {
            limits
                .check_dimensions(width, height)
                .map_err(|e| CodecError::of(at!(PngError::LimitExceeded(e))))?;
            // Check max_frames (new frame count = current + 1)
            limits
                .check_frames(new_count)
                .map_err(|e| CodecError::of(at!(PngError::LimitExceeded(e))))?;
            // Check cumulative max_total_pixels across frames
            limits
                .check_total_pixels(new_total_pixels)
                .map_err(|e| CodecError::of(at!(PngError::LimitExceeded(e))))?;
            // Check cumulative max_animation_ms across frames
            limits
                .check_animation_ms(new_duration_ms)
                .map_err(|e| CodecError::of(at!(PngError::LimitExceeded(e))))?;
            // Check max_memory (cumulative pixel data size)
            limits
                .check_memory(new_cumulative)
                .map_err(|e| CodecError::of(at!(PngError::LimitExceeded(e))))?;
        }
        let Some(transparent) = apng_descriptor(descriptor) else {
            return Err(Self::reject(zencodec::UnsupportedOperation::PixelFormat));
        };
        let layout = if descriptor.layout().sample() == zenpixels::SampleType::U16 {
            FrameLayout::Rgba16
        } else if transparent {
            FrameLayout::Rgba8
        } else {
            FrameLayout::Rgb8
        };
        let (packed, opaque) =
            Self::pack_frame_to(&pixels, layout, active).map_err(CodecError::of)?;
        self.frames
            .try_reserve(1)
            .map_err(|e| CodecError::of(at!(PngError::OutOfMemory(e.to_string()))))?;
        self.cumulative_pixel_bytes = new_cumulative;
        self.cumulative_pixels = new_total_pixels;
        self.cumulative_duration_ms = new_duration_ms;
        self.transparent_input |= transparent;
        if self.frame_descriptor.is_none() {
            self.capture_first_frame(&pixels).map_err(CodecError::of)?;
        }
        if canvas_unset {
            self.canvas_width = width;
            self.canvas_height = height;
        }
        self.frames.push(AccumulatedFrame {
            pixels: packed,
            layout,
            opaque,
            delay_num,
            delay_den,
        });
        how_far::ProgressExt::step(active, 1)
            .map_err(|e| CodecError::of(at!(PngError::from(e))))?;
        Ok(())
    }

    /// Streams when the frame count is declared, the cross-frame optimizer
    /// is off (effort 2 or less, or 16-bit samples) and the colour type
    /// cannot depend on later frames (16-bit, a descriptor without
    /// transparency, or the RGBA-to-RGB reduction disabled). Each frame is
    /// then written as it is pushed, against the one before: lag 0, the
    /// same bytes as `finish` would write. The header waits for the first
    /// frame, whose colour context can add ICC or CICP metadata.
    fn begin(
        &mut self,
        width: u32,
        height: u32,
        descriptor: PixelFormat,
        frame_count: Option<u32>,
    ) -> Result<zencodec::encode::AnimationOutputTiming, At<CodecError>> {
        use zencodec::encode::AnimationOutputTiming;
        let invalid = |m: &str| CodecError::of(at!(PngError::InvalidInput(m.into())));
        if self.begun {
            return Err(invalid("begin called twice"));
        }
        if !self.frames.is_empty() {
            return Err(invalid("begin after push_frame"));
        }
        let canvas_unset = self.canvas_width == 0 && self.canvas_height == 0;
        if width == 0
            || height == 0
            || (!canvas_unset && (width, height) != (self.canvas_width, self.canvas_height))
        {
            return Err(invalid(
                "APNG frame dimensions must match its nonempty canvas",
            ));
        }
        let Some(transparent) = apng_descriptor(&descriptor) else {
            return Err(Self::reject(zencodec::UnsupportedOperation::PixelFormat));
        };
        if frame_count == Some(0) {
            return Err(invalid("APNG requires at least one frame"));
        }
        if let Some(ref limits) = self.limits {
            limits
                .check_dimensions(width, height)
                .map_err(|e| CodecError::of(at!(PngError::LimitExceeded(e))))?;
            if let Some(n) = frame_count {
                limits
                    .check_frames(n)
                    .map_err(|e| CodecError::of(at!(PngError::LimitExceeded(e))))?;
                let total = u64::from(width)
                    .saturating_mul(u64::from(height))
                    .saturating_mul(u64::from(n));
                limits
                    .check_total_pixels(total)
                    .map_err(|e| CodecError::of(at!(PngError::LimitExceeded(e))))?;
            }
        }
        let bit_depth = if descriptor.layout().sample() == zenpixels::SampleType::U16 {
            16
        } else {
            8
        };
        if let Some((base, count)) = self.adaptive_effort.zip(frame_count) {
            let image = ImageCharacteristics::new(width, height, descriptor.clone())
                .with_frame_count(count);
            self.config.compression = operating::adaptive_compression(base, &image);
        }
        let rgb_reduction = self.config.downcast.rgba_to_rgb;
        let streams = frame_count.is_some_and(|n| {
            !crate::encoder::apng::apng_uses_optimizer(
                bit_depth,
                self.config.compression.effort(),
                self.config.preserve_transparent_rgb,
                n as usize,
            ) && (bit_depth == 16 || !transparent || !rgb_reduction)
        });
        // Validated: commit.
        self.begun = true;
        self.declared_frames = frame_count;
        if canvas_unset {
            self.canvas_width = width;
            self.canvas_height = height;
        }
        let (Some(frame_count), true) = (frame_count, streams) else {
            return Ok(AnimationOutputTiming::AT_FINISH);
        };
        self.streaming = Some(ApngStreaming {
            width,
            height,
            descriptor,
            frame_count,
            pushed: 0,
            // A descriptor without transparency is RGB data: writing RGB
            // drops nothing, so the reduction flag does not apply.
            opaque: bit_depth == 8 && !transparent,
            bit_depth,
            writer: None,
            metadata: None,
            out: zencodec::encode::OutputBuffer::new(),
        });
        Ok(AnimationOutputTiming::streaming(0))
    }

    fn pending_output(&self) -> &[u8] {
        self.streaming.as_ref().map_or(&[], |st| st.out.pending())
    }

    fn consume_output(&mut self, n: usize) {
        if let Some(st) = &mut self.streaming {
            st.out.consume(n);
        }
    }

    fn take_output(&mut self, into: &mut Vec<u8>) {
        if let Some(st) = &mut self.streaming {
            st.out.take_into(into);
        }
    }

    fn finish(self, pulse: Option<&dyn zencodec::Pulse>) -> Result<EncodeOutput, At<CodecError>> {
        if self.streaming.is_some() {
            let own = self.stop.clone();
            let combined = CombinedPulse::new(own.as_ref(), pulse);
            let active = combined.as_pulse();
            active
                .check()
                .map_err(|e| CodecError::of(at!(PngError::from(e))))?;
            let out = self.finish_streamed().map_err(CodecError::of)?;
            how_far::ProgressExt::step(active, 1)
                .map_err(|e| CodecError::of(at!(PngError::from(e))))?;
            return Ok(out);
        }
        if let Some(n) = self.declared_frames
            && self.frames.len() as u64 != u64::from(n)
        {
            return Err(CodecError::of(at!(PngError::InvalidState(alloc::format!(
                "finish: {} APNG frames pushed, {n} declared at begin",
                self.frames.len()
            )))));
        }
        self.do_finish(pulse).map_err(CodecError::of)
    }
}

impl PngAnimationFrameEncoder {
    fn do_finish(self, pulse: Option<&dyn zencodec::Pulse>) -> Result<EncodeOutput, At<PngError>> {
        let Self {
            mut frames,
            metadata_requirement,
            discard_icc,
            canvas_width,
            canvas_height,
            config,
            adaptive_effort,
            metadata,
            loop_count,
            limits,
            stop: own_stop,
            frame_descriptor,
            policy,
            transparent_input,
            ..
        } = self;
        let combined = CombinedPulse::new(own_stop.as_ref(), pulse);
        let active = combined.as_pulse();
        active.check().map_err(|e| at!(PngError::from(e)))?;

        if frames.is_empty() {
            return Err(at!(PngError::InvalidState(
                "APNG frame encoder: no frames pushed".into(),
            )));
        }

        let mut apng_config = crate::encode::ApngEncodeConfig {
            encode: config,
            num_plays: loop_count,
        };
        if let Some(base) = adaptive_effort {
            let image = ImageCharacteristics::new(
                canvas_width,
                canvas_height,
                frame_descriptor.clone().unwrap_or(PixelFormat::RGBA8_SRGB),
            )
            .with_frame_count(u32::try_from(frames.len()).unwrap_or(u32::MAX));
            apng_config.encode.compression = operating::adaptive_compression(base, &image);
        }
        // Frames with no alpha channel are written as RGB: not a downcast.
        apng_config.encode.downcast.rgba_to_rgb |= !transparent_input;

        let metadata = apply_encode_policy(
            metadata.as_ref(),
            policy.as_ref(),
            Some(4),
            apng_config.encode.cicp,
        )?;
        if let Some(required) = &metadata_requirement {
            check_required_metadata(
                required,
                metadata.as_ref(),
                &apng_config.encode,
                discard_icc,
            )?;
        }
        let bit_depth = if frame_descriptor
            .is_some_and(|d| d.layout().sample() == zenpixels::SampleType::U16)
        {
            16
        } else {
            8
        };
        // The written layout: RGB when every frame is opaque and the
        // reduction is allowed, RGBA otherwise; always RGBA16 at 16 bits.
        // Frames stored otherwise are normalized here, once each.
        let opaque = bit_depth == 8
            && apng_config.encode.downcast.rgba_to_rgb
            && frames.iter().all(|f| f.opaque);
        let (want, bpp): (FrameLayout, usize) = if bit_depth == 16 {
            (FrameLayout::Rgba16, 8)
        } else if opaque {
            (FrameLayout::Rgb8, 3)
        } else {
            (FrameLayout::Rgba8, 4)
        };
        let expected = canvas_width as usize * canvas_height as usize * bpp;
        for f in &mut frames {
            f.pixels = match (f.layout, want) {
                (FrameLayout::Rgba8, FrameLayout::Rgb8) => {
                    let mut rgb = alloc::vec![0u8; f.pixels.len() / 4 * 3];
                    garb::bytes::rgba_to_rgb(&f.pixels, &mut rgb)
                        .map_err(|e| at!(PngError::InvalidInput(e.to_string())))?;
                    rgb
                }
                (FrameLayout::Rgb8, FrameLayout::Rgba8) => {
                    let mut rgba = alloc::vec![0u8; f.pixels.len() / 3 * 4];
                    garb::bytes::rgb_to_rgba(&f.pixels, &mut rgba)
                        .map_err(|e| at!(PngError::InvalidInput(e.to_string())))?;
                    rgba
                }
                _ => continue,
            };
        }
        let inputs: Vec<crate::encode::PackedFrame<'_>> = frames
            .iter()
            .map(|f| crate::encode::PackedFrame {
                pixels: &f.pixels[..expected],
                delay_num: f.delay_num,
                delay_den: f.delay_den,
            })
            .collect();

        let write_meta = crate::encode::apng_write_meta(&apng_config.encode, metadata.as_ref());
        let data = crate::encoder::apng::encode_apng_packed_depth(
            &inputs,
            canvas_width,
            canvas_height,
            bit_depth,
            opaque,
            &write_meta,
            apng_config.num_plays,
            apng_config.encode.compression.effort(),
            apng_config.encode.preserve_transparent_rgb,
            if apng_config.encode.parallel && apng_config.encode.max_threads != 1 {
                apng_config.encode.max_threads
            } else {
                1
            },
            active,
            apng_config.encode.compression_deadline(),
        )?;

        how_far::ProgressExt::step(active, frames.len() as u64)
            .map_err(|e| at!(PngError::from(e)))?;

        if let Some(limits) = &limits {
            limits
                .check_output_size(data.len() as u64)
                .map_err(|e| at!(PngError::LimitExceeded(e)))?;
        }

        Ok(EncodeOutput::new(data, ImageFormat::Png))
    }
}

// ── PngDecoderConfig ─────────────────────────────────────────────────

/// PNG decoder configuration implementing [`DecoderConfig`](zencodec::decode::DecoderConfig).
#[derive(Clone, Debug)]
pub struct PngDecoderConfig {
    limits: ResourceLimits,
}

impl PngDecoderConfig {
    /// Create a default PNG decoder config with safe resource limits.
    #[must_use]
    pub fn new() -> Self {
        Self {
            limits: ResourceLimits::none()
                .with_max_pixels(PngDecodeConfig::DEFAULT_MAX_PIXELS)
                .with_max_memory(PngDecodeConfig::DEFAULT_MAX_MEMORY),
        }
    }
}

impl PngDecoderConfig {
    /// Select sequential or automatic parallel decoding.
    ///
    /// A [`ResourceLimits::with_threading`](zencodec::ResourceLimits::with_threading)
    /// override on a [`PngDecodeJob`] takes precedence when set.
    #[must_use]
    pub fn with_threading(mut self, policy: zencodec::ThreadingPolicy) -> Self {
        self.limits = self.limits.with_threading(policy);
        self
    }

    fn direct_decode_config(&self) -> PngDecodeConfig {
        PngDecodeConfig {
            max_pixels: self.limits.max_pixels,
            max_memory_bytes: self.limits.max_memory_bytes,
            skip_decompression_checksum: true,
            skip_critical_chunk_crc: true,
            max_threads: decode_threads(self.limits.threading()),
            collect_unknown_chunks: false,
            alloc_pref: self.limits.prefer_fallible_allocations,
        }
    }

    /// Create a decode job by consuming this config.
    ///
    /// This is an inherent convenience that avoids importing `DecoderConfig`.
    /// Equivalent to `DecoderConfig::job(self)`.
    #[must_use]
    pub fn job_static(self) -> PngDecodeJob {
        PngDecodeJob {
            config: self,
            stop: None,
            limits: None,
            policy: None,
            start_frame_index: 0,
            orientation: zencodec::OrientationHint::Preserve,
        }
    }

    /// Convenience: decode in one call (native format).
    pub fn decode(&self, data: &[u8]) -> Result<DecodeOutput, At<PngError>> {
        use zencodec::decode::DecoderConfig;
        self.clone()
            .job()
            .into_png_decoder(Cow::Borrowed(data), &[])
            .decode_inner()
    }

    /// Convenience: probe image header.
    pub fn probe(&self, data: &[u8]) -> Result<ImageInfo, At<PngError>> {
        use zencodec::decode::DecoderConfig;
        self.clone().job().probe_inner(data)
    }

    /// Convenience: probe header (alias for backwards compatibility).
    pub fn probe_header(&self, data: &[u8]) -> Result<ImageInfo, At<PngError>> {
        self.probe(data)
    }

    // Direct integer paths preserve codes. The float paths linearize sRGB.
    // Validate before the first write, including on the interlaced fallback.
    fn check_destination(
        &self,
        data: &[u8],
        dst: &PixelViewMut<'_>,
        layout: SampleLayout,
    ) -> crate::error::Result<()> {
        crate::pixel::require_layout(dst.format(), layout)?;
        self.limits
            .check_input_size(data.len() as u64)
            .map_err(|e| at!(PngError::LimitExceeded(e)))?;
        dst.format()
            .validate()
            .map_err(crate::error::invalid_buffer)?;
        if layout.order().has_alpha_slot() && dst.format().color().alpha() != AlphaMode::Straight {
            return Err(at!(PngError::InvalidBuffer(
                "expected straight alpha".into()
            )));
        }
        // Integer destinations can request just the stored codes. Float
        // decoding always applies the sRGB curve, even for untagged output.
        let numeric = matches!(dst.format().color(), ColorSpace::Untagged { .. });
        let float = layout.sample() == zenpixels::SampleType::F32;
        if numeric && !float {
            return Ok(());
        }
        let info = crate::decoder::probe_png_with(data, true)?;
        let expected = if float {
            // Check the source model, including RGB primaries for RGB-to-gray.
            let srgb = if matches!(info.color_type, 0 | 4) {
                PixelFormat::GRAY8_SRGB
            } else {
                PixelFormat::RGB8_SRGB
            };
            if decoded_spec_for_policy(srgb.clone(), &info, None)? != srgb {
                return Err(at!(PngError::InvalidInput(
                    "direct float decode requires sRGB input".into()
                )));
            }
            crate::pixel::default_spec(layout)
        } else {
            decoded_spec_for_policy(crate::pixel::default_spec(layout), &info, None)?
        };
        if !numeric && dst.format() != &expected {
            return Err(at!(PngError::InvalidBuffer(
                "destination color does not match decoded pixels".into()
            )));
        }
        Ok(())
    }

    fn try_decode_into_direct(
        &self,
        data: &[u8],
        dst: &mut PixelViewMut<'_>,
        target: crate::decoder::direct::DirectTarget,
    ) -> Result<Option<ImageInfo>, At<PngError>> {
        let cfg = self.direct_decode_config();
        let dst_w = dst.width() as usize;
        let dst_h = dst.height() as usize;
        let Some((dst_bytes, dst_stride)) = dst.as_strided_mut() else {
            return Ok(None);
        };
        match crate::decoder::direct::decode_into_target_strided(
            data,
            dst_bytes,
            dst_w,
            dst_h,
            dst_stride,
            target,
            &self.limits,
            &cfg,
            &how_far::NoPulse,
        )? {
            Some(png_info) => {
                let probe = crate::detect::PngProbe::from_info(&png_info);
                let info = convert_info(&png_info).with_source_encoding_details(probe);
                Ok(Some(info))
            }
            None => Ok(None),
        }
    }

    /// Convenience: decode directly into an RGB8 target buffer without
    /// allocating a full-frame intermediate pixel buffer for non-interlaced PNGs.
    ///
    /// Tagged destinations must match the decoded color. An explicit
    /// [`ColorSpace::Untagged`] requests numeric samples only. Inspect the
    /// returned image information for source color declarations.
    pub fn decode_into_rgb8(
        &self,
        data: &[u8],
        mut dst: PixelViewMut<'_>,
    ) -> Result<ImageInfo, At<PngError>> {
        self.check_destination(data, &dst, SampleLayout::RGB8)?;
        if let Some(info) =
            self.try_decode_into_direct(data, &mut dst, crate::decoder::direct::DirectTarget::Rgb8)?
        {
            return Ok(info);
        }
        let output = self.decode(data)?;
        let info = output.info().clone();
        let pixels = output.into_buffer();
        let src = to_rgb8(pixels);
        copy_rows_u8(&src, &mut dst);
        Ok(info)
    }

    /// Convenience: decode directly into an RGB16 target buffer without
    /// allocating a full-frame intermediate pixel buffer for non-interlaced PNGs.
    ///
    /// Tagged destinations must match the decoded color. An explicit
    /// [`ColorSpace::Untagged`] requests numeric samples only. Inspect the
    /// returned image information for source color declarations.
    pub fn decode_into_rgb16(
        &self,
        data: &[u8],
        mut dst: PixelViewMut<'_>,
    ) -> Result<ImageInfo, At<PngError>> {
        self.check_destination(data, &dst, SampleLayout::RGB16)?;
        if let Some(info) = self.try_decode_into_direct(
            data,
            &mut dst,
            crate::decoder::direct::DirectTarget::Rgb16,
        )? {
            return Ok(info);
        }
        let output = self.decode(data)?;
        let info = output.info().clone();
        let pixels = output.into_buffer();
        decode_into_rgb16(pixels, &mut dst);
        Ok(info)
    }

    /// Convenience: decode directly into an RGB F32 target buffer without
    /// allocating a full-frame intermediate pixel buffer for non-interlaced PNGs.
    ///
    /// Converts sRGB samples to linear floats. Unsupported source colors
    /// return an error before any write, even for an untagged destination.
    /// Tagged destinations must match the linear output color.
    pub fn decode_into_rgb_f32(
        &self,
        data: &[u8],
        mut dst: PixelViewMut<'_>,
    ) -> Result<ImageInfo, At<PngError>> {
        self.check_destination(data, &dst, SampleLayout::RGBF32)?;
        if let Some(info) = self.try_decode_into_direct(
            data,
            &mut dst,
            crate::decoder::direct::DirectTarget::RgbF32,
        )? {
            return Ok(info);
        }
        let output = self.decode(data)?;
        let info = output.info().clone();
        let pixels = output.into_buffer();
        decode_into_rgb_f32(pixels, &mut dst);
        Ok(info)
    }

    /// Convenience: decode directly into an RGBA F32 target buffer without
    /// allocating a full-frame intermediate pixel buffer for non-interlaced PNGs.
    ///
    /// Converts sRGB samples to linear floats. Unsupported source colors
    /// return an error before any write, even for an untagged destination.
    /// Tagged destinations must match the linear output color.
    pub fn decode_into_rgba_f32(
        &self,
        data: &[u8],
        mut dst: PixelViewMut<'_>,
    ) -> Result<ImageInfo, At<PngError>> {
        self.check_destination(data, &dst, SampleLayout::RGBAF32)?;
        if let Some(info) = self.try_decode_into_direct(
            data,
            &mut dst,
            crate::decoder::direct::DirectTarget::RgbaF32,
        )? {
            return Ok(info);
        }
        let output = self.decode(data)?;
        let info = output.info().clone();
        let pixels = output.into_buffer();
        decode_into_rgba_f32(pixels, &mut dst);
        Ok(info)
    }

    /// Convenience: decode directly into a Gray F32 target buffer without
    /// allocating a full-frame intermediate pixel buffer for non-interlaced PNGs.
    ///
    /// Converts sRGB samples to linear floats. Unsupported source colors
    /// return an error before any write, even for an untagged destination.
    /// Tagged destinations must match the linear output color.
    pub fn decode_into_gray_f32(
        &self,
        data: &[u8],
        mut dst: PixelViewMut<'_>,
    ) -> Result<ImageInfo, At<PngError>> {
        self.check_destination(data, &dst, SampleLayout::GRAYF32)?;
        if let Some(info) = self.try_decode_into_direct(
            data,
            &mut dst,
            crate::decoder::direct::DirectTarget::GrayF32,
        )? {
            return Ok(info);
        }
        let output = self.decode(data)?;
        let info = output.info().clone();
        let pixels = output.into_buffer();
        decode_into_gray_f32(pixels, &mut dst);
        Ok(info)
    }
}

impl Default for PngDecoderConfig {
    fn default() -> Self {
        Self::new()
    }
}

static PNG_DECODE_CAPS: DecodeCapabilities = DecodeCapabilities::new()
    .with_incremental(true)
    .with_inventory(cfg!(feature = "inventory"))
    .with_icc(true)
    .with_exif(true)
    .with_xmp(true)
    .with_cicp(true)
    .with_stop(true)
    .with_animation(true)
    .with_cheap_probe(true)
    .with_native_gray(true)
    .with_native_16bit(true)
    .with_native_alpha(true)
    .with_streaming(true)
    .with_enforces_max_pixels(true)
    .with_enforces_max_memory(true)
    .with_enforces_max_input_bytes(true);

impl zencodec::decode::DecoderConfig for PngDecoderConfig {
    type Error = At<CodecError>;
    type Job<'a> = PngDecodeJob;

    fn formats() -> &'static [ImageFormat] {
        &[ImageFormat::Png]
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        DECODE_DESCRIPTORS
    }

    fn capabilities() -> &'static DecodeCapabilities {
        &PNG_DECODE_CAPS
    }

    fn estimate_decode_resources(
        &self,
        image: &zencodec::estimate::ImageCharacteristics,
        compute: &zencodec::estimate::ComputeEnvironment,
    ) -> zencodec::estimate::ResourceEstimate {
        use zencodec::estimate::{ResourceEstimate, ThreadingInformation};
        let bpp = image.pixel_format().layout().bytes_per_pixel() as u8;
        match crate::heuristics::estimate_decode(image.width(), image.height(), bpp) {
            Some(e) => ResourceEstimate::new(e.peak_memory_bytes, e.time_ms as u64)
                // A format negotiation that needs `pixels.convert_to(target)` (codec.rs)
                // holds the native decode buffer AND the converted output concurrently —
                // the conservative peak adds the output buffer. The common path
                // (native == target, no conversion) is `typ`.
                .with_peak_memory_bytes_max(e.peak_memory_bytes.saturating_add(e.output_bytes))
                .with_threading(ThreadingInformation::SERIAL)
                .at_cores(compute.cores()),
            None => ResourceEstimate::conservative(image).at_cores(compute.cores()),
        }
    }

    fn job<'a>(self) -> Self::Job<'a> {
        PngDecodeJob {
            config: self,
            stop: None,
            limits: None,
            policy: None,
            start_frame_index: 0,
            orientation: zencodec::OrientationHint::Preserve,
        }
    }
}

// ── PngDecodeJob ─────────────────────────────────────────────────────

/// Per-operation PNG decode job.
pub struct PngDecodeJob {
    config: PngDecoderConfig,
    stop: Option<zencodec::SharedPulse>,
    limits: Option<ResourceLimits>,
    policy: Option<zencodec::decode::DecodePolicy>,
    start_frame_index: u32,
    orientation: zencodec::OrientationHint,
}

impl<'a> zencodec::decode::DecodeJob<'a> for PngDecodeJob {
    type Error = At<CodecError>;
    type Dec = PngDecoder<'a>;
    type StreamDec = PngStreamingDecoder<'a>;
    type AnimationFrameDec = PngAnimationFrameDecoder;

    fn with_pulse(mut self, stop: zencodec::SharedPulse) -> Self {
        self.stop = Some(stop);
        self
    }

    fn with_limits(mut self, limits: ResourceLimits) -> Self {
        self.limits = Some(limits);
        self
    }

    /// Admits metadata gates (`allow_icc`, `allow_exif`, `allow_xmp`),
    /// `allow_progressive`, `allow_animation`, `strict`, and refusing
    /// truncated input (`allow_truncated: false`). PNG has no partial-image
    /// mode, so `allow_truncated: true` is refused.
    fn try_set_policy(
        &mut self,
        policy: zencodec::decode::DecodePolicy,
    ) -> Result<(), zencodec::UnsupportedOperation> {
        if policy == zencodec::decode::DecodePolicy::none() {
            return Ok(());
        }
        let mut admitted = zencodec::decode::DecodePolicy::none();
        admitted.allow_icc = policy.allow_icc;
        admitted.allow_exif = policy.allow_exif;
        admitted.allow_xmp = policy.allow_xmp;
        admitted.allow_progressive = policy.allow_progressive;
        admitted.allow_animation = policy.allow_animation;
        admitted.strict = policy.strict;
        if policy.allow_truncated == Some(false) {
            admitted.allow_truncated = Some(false);
        }
        // Any other field, including one a later zencodec adds, differs.
        if admitted != policy {
            return Err(zencodec::UnsupportedOperation::DecodePolicy);
        }
        self.policy = Some(policy);
        Ok(())
    }

    fn with_orientation(mut self, hint: zencodec::OrientationHint) -> Self {
        self.orientation = hint;
        self
    }

    fn with_start_frame_index(mut self, index: u32) -> Self {
        self.start_frame_index = index;
        self
    }

    fn probe(&self, data: &[u8]) -> Result<ImageInfo, At<CodecError>> {
        self.probe_inner_with(data, false).map_err(CodecError::of)
    }

    fn probe_full(&self, data: &[u8]) -> Result<ImageInfo, At<CodecError>> {
        self.probe_inner_with(data, true).map_err(CodecError::of)
    }

    #[cfg(feature = "inventory")]
    fn inventory(&self, data: &[u8]) -> Result<zencodec::inventory::Inventory, At<CodecError>> {
        self.limits
            .as_ref()
            .unwrap_or(&self.config.limits)
            .check_input_size(data.len() as u64)
            .map_err(|e| CodecError::of(at!(PngError::LimitExceeded(e))))?;
        let cancel: &dyn enough::Stop = match self.stop {
            Some(ref s) => s as &dyn enough::Stop,
            None => &how_far::NoPulse,
        };
        let opts = crate::inventory::Options {
            strict_crc: self.policy.as_ref().is_some_and(|p| p.strict == Some(true)),
            drop_icc: self.policy.as_ref().is_some_and(|p| !p.resolve_icc(true)),
            drop_exif: self.policy.as_ref().is_some_and(|p| !p.resolve_exif(true)),
            drop_xmp: self.policy.as_ref().is_some_and(|p| !p.resolve_xmp(true)),
            no_animation: self
                .policy
                .as_ref()
                .is_some_and(|p| !p.resolve_animation(true)),
            no_progressive: self
                .policy
                .as_ref()
                .is_some_and(|p| !p.resolve_progressive(true)),
            limits: *self.limits.as_ref().unwrap_or(&self.config.limits),
        };
        crate::inventory::walk(data, cancel, opts).map_err(|e| CodecError::of(at!(e)))
    }

    fn output_info(&self, data: &[u8]) -> Result<OutputInfo, At<CodecError>> {
        let info = crate::decode::probe(data).map_err(CodecError::of)?;
        // Derive has_trns: has_alpha is set for color types 4/6 (intrinsic alpha)
        // or when a tRNS chunk is present. If has_alpha is true but color_type
        // doesn't have intrinsic alpha, then tRNS must be present.
        let intrinsic_alpha = info.color_type == 4 || info.color_type == 6;
        let has_trns = info.has_alpha && !intrinsic_alpha;
        let native_format = decoded_spec_for_policy(
            native_output_descriptor(info.color_type, info.bit_depth, has_trns),
            &info,
            self.policy.as_ref(),
        )
        .map_err(CodecError::of)?;
        let intrinsic = info
            .exif
            .as_deref()
            .and_then(zencodec::helpers::parse_exif_orientation)
            .unwrap_or(zencodec::Orientation::Identity);
        let resolved = if self.orientation.bakes() {
            resolve_orientation(self.orientation, intrinsic)
        } else {
            zencodec::Orientation::Identity
        };
        let (ow, oh) = resolved.output_dimensions(info.width, info.height);
        Ok(OutputInfo::full_decode(ow, oh, native_format)
            .with_alpha(info.has_alpha)
            .with_orientation_applied(resolved))
    }

    fn decoder(
        self,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<PngDecoder<'a>, At<CodecError>> {
        Ok(self.into_png_decoder(data, preferred))
    }

    fn streaming_decoder(
        self,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<PngStreamingDecoder<'a>, At<CodecError>> {
        PngStreamingDecoder::new(
            data,
            &self.config,
            self.stop,
            self.limits.as_ref(),
            self.policy.as_ref(),
            self.orientation,
            preferred,
        )
        .map_err(CodecError::of)
    }

    fn animation_frame_decoder(
        self,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<PngAnimationFrameDecoder, At<CodecError>> {
        // Reject animation when policy forbids it
        if let Some(ref policy) = self.policy
            && !policy.resolve_animation(true)
        {
            return Err(PngError::PolicyRejected(
                zencodec::errors::PolicyKind::Decode,
                "animation rejected by decode policy".into(),
            )
            .into());
        }
        // Check input size limit
        let effective_limits = self.limits.as_ref().unwrap_or(&self.config.limits);
        effective_limits
            .check_input_size(data.len() as u64)
            .map_err(|e| CodecError::of(at!(PngError::LimitExceeded(e))))?;
        PngAnimationFrameDecoder::new(
            data,
            effective_limits,
            self.stop,
            self.policy.as_ref(),
            preferred,
            self.start_frame_index,
        )
        .map_err(CodecError::of)
    }

    fn push_decoder(
        self,
        data: Cow<'a, [u8]>,
        sink: &mut dyn zencodec::decode::DecodeRowSink,
        preferred: &[PixelFormat],
    ) -> Result<OutputInfo, At<CodecError>> {
        push_decoder_native(self, data, sink, preferred)
    }

    fn wrap_sink_error(err: zencodec::decode::SinkError) -> At<CodecError> {
        CodecError::of(sink_error(err))
    }

    #[cfg(feature = "controlled-decode")]
    fn dyn_controlled_decoder(
        self,
        preferred: &[PixelFormat],
        storage: zencodec::storage::StorageBudget,
    ) -> Result<
        alloc::boxed::Box<zencodec::decode::DynControlledDecoder>,
        zencodec::decode::BoxedError,
    > {
        controlled::start(self, preferred, storage)
    }

    /// Incremental (sans-I/O) decode: the header is reported as soon as it
    /// probes, and the image decodes through `push_decoder` once the whole
    /// file is offered (zenflate's inflate cannot yet resume between inputs).
    fn dyn_incremental_decoder(
        self,
        preferred: &[PixelFormat],
    ) -> Result<
        alloc::boxed::Box<zencodec::decode::DynIncrementalDecoder>,
        zencodec::decode::BoxedError,
    > {
        Ok(zencodec::decode::erase_incremental(
            zencodec::helpers::WholeFileIncremental::new(self, preferred),
        ))
    }
}

impl PngDecodeJob {
    /// Build the concrete [`PngDecoder`] (infallible). Shared by the
    /// [`DecodeJob::decoder`](zencodec::decode::DecodeJob::decoder) trait method
    /// (which returns the `At<CodecError>` envelope) and the codec's inherent
    /// `decode`/`decode_into_*` convenience API (which returns the rich
    /// `At<PngError>`).
    fn into_png_decoder<'a>(
        self,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> PngDecoder<'a> {
        PngDecoder {
            config: self.config,
            stop: self.stop,
            limits: self.limits,
            policy: self.policy,
            orientation: self.orientation,
            data,
            preferred: preferred.to_vec(),
        }
    }

    /// Probe the header, returning the rich `At<PngError>`. Backs both the
    /// `DecodeJob::probe` trait method (wrapped into the envelope) and the
    /// inherent `PngDecoderConfig::probe` convenience method.
    fn probe_inner(&self, data: &[u8]) -> Result<ImageInfo, At<PngError>> {
        self.probe_inner_with(data, false)
    }

    /// Discovery-first probe: honors caller cancellation (`Stop`),
    /// `max_input_bytes`, actual probe-time ancillary memory bounds,
    /// `DecodePolicy` metadata suppression (skipping decompression of
    /// disallowed `iCCP`/`iTXt` chunks) and strict framing, and (for
    /// `probe_full`) `max_frames` scan bounds — without rejecting valid
    /// oversized image dimensions or future full-raster decode budgets.
    fn probe_inner_with(
        &self,
        data: &[u8],
        enforce_max_frames: bool,
    ) -> Result<ImageInfo, At<PngError>> {
        if let Some(ref stop) = self.stop {
            enough::Stop::check(stop).map_err(|e| at!(PngError::from(e)))?;
        }
        let limits = self.limits.as_ref().unwrap_or(&self.config.limits);
        limits
            .check_input_size(data.len() as u64)
            .map_err(|e| at!(PngError::LimitExceeded(e)))?;
        check_truncation_policy(data, self.policy.as_ref())?;
        let opts = crate::decoder::ProbeOptions {
            skip_critical_crc: false,
            stop: self.stop.as_ref().map(|s| s as &dyn enough::Stop),
            allow_icc: self.policy.as_ref().is_none_or(|p| p.resolve_icc(true)),
            // Read raw eXIf (still bounded by max_memory_bytes) so `convert_info`
            // extracts orientation; `apply_policy_to_info` then strips the raw
            // EXIF blob when `allow_exif = false`.
            allow_exif: true,
            allow_xmp: self.policy.as_ref().is_none_or(|p| p.resolve_xmp(true)),
            max_memory_bytes: limits.max_memory_bytes,
            max_frames: if enforce_max_frames {
                limits.max_frames
            } else {
                None
            },
        };
        let info = crate::decoder::probe_png_with_options(data, &opts)?;
        let mut image_info = convert_info(&info)
            .with_source_encoding_details(crate::detect::PngProbe::from_info(&info));
        apply_policy_to_info(&mut image_info, self.policy.as_ref());
        Ok(report_probe_for_hint(image_info, self.orientation))
    }
}

// ── PngDecoder ───────────────────────────────────────────────────────

/// Single-image PNG decoder.
pub struct PngDecoder<'a> {
    config: PngDecoderConfig,
    stop: Option<zencodec::SharedPulse>,
    limits: Option<ResourceLimits>,
    policy: Option<zencodec::decode::DecodePolicy>,
    orientation: zencodec::OrientationHint,
    data: Cow<'a, [u8]>,
    preferred: Vec<PixelFormat>,
}

impl PngDecoder<'_> {
    fn effective_config(&self) -> PngDecodeConfig {
        let limits = self.limits.as_ref().unwrap_or(&self.config.limits);
        let config = PngDecodeConfig {
            max_pixels: limits.max_pixels,
            max_memory_bytes: limits.max_memory_bytes,
            skip_decompression_checksum: true,
            skip_critical_chunk_crc: true,
            max_threads: decode_threads(limits.threading()),
            collect_unknown_chunks: false,
            alloc_pref: limits.prefer_fallible_allocations,
        };
        apply_decode_policy(config, self.policy.as_ref())
    }
}

impl zencodec::decode::Decode for PngDecoder<'_> {
    type Error = At<CodecError>;

    fn decode(self) -> Result<DecodeOutput, At<CodecError>> {
        self.decode_inner().map_err(CodecError::of)
    }
}

impl PngDecoder<'_> {
    fn decode_inner(self) -> Result<DecodeOutput, At<PngError>> {
        let pulse: &dyn how_far::Pulse = match self.stop {
            Some(ref s) => s,
            None => &how_far::NoPulse,
        };
        pulse.check().map_err(|e| at!(PngError::from(e)))?;
        // Check progressive and truncation policy before decoding
        check_progressive_policy(&self.data, self.policy.as_ref())?;
        check_truncation_policy(&self.data, self.policy.as_ref())?;
        // Check input size limit
        let effective_limits = self.limits.as_ref().unwrap_or(&self.config.limits);
        effective_limits
            .check_input_size(self.data.len() as u64)
            .map_err(|e| at!(PngError::LimitExceeded(e)))?;
        // Check max_width / max_height before decoding
        let png_config = self.effective_config();
        let probe_info =
            crate::decoder::probe_png_with(&self.data, png_config.skip_critical_chunk_crc)?;
        effective_limits
            .check_dimensions(probe_info.width, probe_info.height)
            .map_err(|e| at!(PngError::LimitExceeded(e)))?;
        let result = crate::decoder::decode_png_with_pulse(&self.data, &png_config, pulse)?;
        // Build the probe from decoder state instead of a second full-file
        // chunk scan. Every PngProbe field is already present in PngInfo
        // (palette_size, compressed_data_size, creating_tool, dimensions,
        // color type, bit depth, alpha, interlace, sequence). The previous
        // `crate::detect::probe(&self.data)` call re-parsed the entire file.
        // Other detect::probe call sites (probe-only paths) are untouched.
        let probe = crate::detect::PngProbe::from_info(&result.info);
        let mut info = convert_info(&result.info);
        apply_policy_to_info(&mut info, self.policy.as_ref());
        let pixels = tag_decoded_pixels(
            result.pixels,
            &result.info,
            info.source_color.icc_profile.clone(),
        )?;
        let mut pixels = negotiate_and_convert(pixels, &self.preferred);
        // sBIT is a source claim. Measure the delivered integer samples independently.
        if matches!(
            pixels.format().layout().sample(),
            SampleType::U8 | SampleType::U16
        ) {
            let exact = zenpixels::sample::ExactDepth::measure(&pixels.as_view())
                .map_err(|e| at!(PngError::InvalidBuffer(e.to_string())))?;
            pixels.assume_claims(pixels.attached_claims().with_depth(exact));
        }
        pulse.check().map_err(|e| at!(PngError::from(e)))?;
        if self.orientation.bakes() {
            let resolved = resolve_orientation(self.orientation, info.orientation);
            if !resolved.is_identity() {
                let cur_bytes = u64::from(pixels.width())
                    .saturating_mul(u64::from(pixels.height()))
                    .saturating_mul(pixels.format().layout().bytes_per_pixel() as u64);
                effective_limits
                    .check_memory(cur_bytes.saturating_mul(2))
                    .map_err(|e| at!(PngError::LimitExceeded(e)))?;
            }
            pixels = zenpixels_convert::orient::apply_orientation_owned_with_pulse(
                pixels,
                resolved,
                Some(pulse),
            )
            .map_err(|e| {
                e.map_error(|e| match e {
                    zenpixels_convert::ConvertError::Cancelled(r) => PngError::from(r),
                    _ => PngError::InvalidBuffer(e.to_string()),
                })
                .at()
                .at_crate(crate::at_crate_info())
            })?;
            info.width = pixels.width();
            info.height = pixels.height();
            info = info.with_orientation(zencodec::Orientation::Identity);
        }
        let mut output = DecodeOutput::new(pixels, info).with_source_encoding_details(probe);
        if !result.warnings.is_empty() {
            output = output.with_extras(result.warnings);
        }
        Ok(match result.info.significant_bits {
            Some(claim) => output.with_extras(claim),
            None => output,
        })
    }
}

// ── Native push_decoder ─────────────────────────────────────────────

/// Determine the native output `PixelFormat` for a given PNG color
/// type, bit depth, and tRNS presence. Must match `build_pixel_data`.
pub(crate) fn native_output_descriptor(
    color_type: u8,
    bit_depth: u8,
    has_trns: bool,
) -> PixelFormat {
    match (color_type, bit_depth, has_trns) {
        (0, 16, false) => PixelFormat::GRAY16_SRGB,
        (0, 16, true) => crate::pixel::default_spec(SampleLayout::GRAYA16),
        (0, _, false) => PixelFormat::GRAY8_SRGB,
        (0, _, true) => PixelFormat::RGBA8_SRGB,
        (2, 16, false) => PixelFormat::RGB16_SRGB,
        (2, 16, true) => PixelFormat::RGBA16_SRGB,
        (2, 8, false) => PixelFormat::RGB8_SRGB,
        (2, 8, true) => PixelFormat::RGBA8_SRGB,
        (3, _, true) => PixelFormat::RGBA8_SRGB,
        (3, _, false) => PixelFormat::RGB8_SRGB,
        (4, 16, _) => crate::pixel::default_spec(SampleLayout::GRAYA16),
        (4, 8, _) => PixelFormat::RGBA8_SRGB,
        (6, 16, _) => PixelFormat::RGBA16_SRGB,
        (6, 8, _) => PixelFormat::RGBA8_SRGB,
        _ => PixelFormat::RGBA8_SRGB, // fallback
    }
}

/// Resolve PNG's color chunks in reader precedence order, keeping the
/// coded samples unchanged. Unprojectable CICP remains in the source metadata.
fn decoded_spec(
    mut spec: PixelFormat,
    info: &crate::decode::PngInfo,
    icc: Option<&alloc::sync::Arc<[u8]>>,
) -> Result<PixelFormat, At<PngError>> {
    use zenpixels::{CustomPrimaries, Gamma, IccColorSpace, RenderingIntent};
    let layout = spec.layout();
    let gray = layout.order().is_gray_family();
    let invalid_format = crate::error::invalid_buffer::<zenpixels::ColorError>;
    let source_gray = matches!(info.color_type, 0 | 4);
    let alpha = spec.color().alpha();
    if let Some(cicp) = info.cicp.filter(|c| c.matrix_coefficients == 0) {
        let transfer =
            Transfer::from_cicp(cicp.transfer_characteristics).unwrap_or(Transfer::Unknown);
        let range = if cicp.full_range {
            SignalRange::Full
        } else {
            SignalRange::Narrow
        };
        let color = if gray {
            ColorSpace::gray(transfer, range, alpha, None)
        } else {
            ColorSpace::rgb(
                Primaries::from_cicp(cicp.color_primaries).unwrap_or(Primaries::Unknown),
                transfer,
                range,
                alpha,
                None,
            )
        };
        return PixelFormat::new(layout, color).map_err(invalid_format);
    }
    if let Some(profile) = icc {
        let expected = if gray {
            IccColorSpace::Gray
        } else {
            IccColorSpace::Rgb
        };
        if IccColorSpace::from_icc(profile) == Some(expected) {
            let color = ColorSpace::from_icc(profile.clone(), alpha, RenderingIntent::default())
                .map_err(invalid_format)?;
            return PixelFormat::new(layout, color).map_err(invalid_format);
        }
        // Gray8/tRNS and APNG can expose a widened RGB canvas. A GRAY
        // profile still belongs to source metadata. Project its identified
        // transfer when possible without attaching its incompatible class.
        if source_gray
            && !gray
            && IccColorSpace::from_icc(profile) == Some(IccColorSpace::Gray)
            && let Some(id) = zenpixels::icc::IccIdentification::from_icc(profile)
        {
            return spec.with_transfer(id.transfer()).map_err(invalid_format);
        }
    }
    if info.srgb_intent.is_some() {
        return Ok(spec);
    }
    if let Some(gamma) = info
        .source_gamma
        .and_then(|g| Gamma::from_encoding_gamma(g as f32 / 100_000.0))
    {
        spec = spec
            .with_transfer(Transfer::Gamma(gamma))
            .map_err(invalid_format)?;
    }
    if let Some(chrm) = info.chromaticities {
        let xy = |x, y| (x as f32 / 100_000.0, y as f32 / 100_000.0);
        let primaries = CustomPrimaries::new(
            xy(chrm.red_x, chrm.red_y),
            xy(chrm.green_x, chrm.green_y),
            xy(chrm.blue_x, chrm.blue_y),
            xy(chrm.white_x, chrm.white_y),
        );
        if let Some(primaries) = primaries {
            spec = spec
                .with_custom_primaries(primaries)
                .map_err(invalid_format)?;
        }
    }
    Ok(spec)
}

fn decoded_spec_for_policy(
    spec: PixelFormat,
    info: &crate::decode::PngInfo,
    policy: Option<&zencodec::decode::DecodePolicy>,
) -> Result<PixelFormat, At<PngError>> {
    let icc = info
        .icc_profile
        .as_ref()
        .filter(|_| policy.is_none_or(|p| p.resolve_icc(true)));
    decoded_spec(
        spec,
        info,
        icc.map(|bytes| alloc::sync::Arc::from(bytes.as_slice()))
            .as_ref(),
    )
}

fn decoded_row_metadata(
    info: &crate::decode::PngInfo,
    icc: Option<alloc::sync::Arc<[u8]>>,
) -> zencodec::decode::RowMetadata {
    use zenpixels::{ColorOrigin, HdrMetadata};

    let mut metadata = zencodec::decode::RowMetadata::default();
    metadata.origin = ColorOrigin::from_icc_cicp(icc, info.cicp).or_else(|| {
        (info.source_gamma.is_some() || info.chromaticities.is_some()).then(ColorOrigin::gama_chrm)
    });
    metadata.hdr = HdrMetadata::new(info.content_light_level, info.mastering_display);
    metadata
}

pub(crate) fn tag_decoded_pixels(
    pixels: PixelBuf,
    info: &crate::decode::PngInfo,
    icc: Option<alloc::sync::Arc<[u8]>>,
) -> Result<PixelBuf, At<PngError>> {
    let spec = decoded_spec(pixels.format().clone(), info, icc.as_ref())?;
    let mut metadata = decoded_row_metadata(info, icc);
    metadata.claims = pixels.attached_claims();
    pixels
        .relabel_format(spec)
        .map(|pixels| metadata.attach_owned(pixels))
        .map_err(crate::error::invalid_buffer)
}

// SinkError erases its concrete type. Lift known traces into the outer
// envelope, retaining every other boxed error (and its sources) intact.
#[track_caller]
fn sink_error(error: zencodec::decode::SinkError) -> At<PngError> {
    // A sink may forward an encoder failure. Lift known traced causes into
    // the outer trace and retain any other boxed error as a typed source.
    let error = match error.downcast::<At<PngError>>() {
        Ok(error) => return error.at().at_crate(crate::at_crate_info()),
        Err(error) => error,
    };
    #[cfg(feature = "quantize")]
    let error = match error.downcast::<At<zenquant::QuantizeError>>() {
        Ok(error) => {
            return error
                .map_error(|cause| PngError::Sink(Box::new(cause)))
                .at()
                .at_crate(crate::at_crate_info());
        }
        Err(error) => error,
    };
    match error.downcast::<At<zenpixels::BufferError>>() {
        Ok(error) => error
            .map_error(|cause| PngError::Sink(Box::new(cause)))
            .at()
            .at_crate(crate::at_crate_info()),
        Err(error) => at!(PngError::Sink(error)),
    }
}

/// Native row-streaming push decoder. Decodes PNG rows one at a time
/// directly into the sink buffer, avoiding the 2x peak memory of the
/// full-decode-then-copy fallback.
///
/// Uses the shared copy path for Adam7 images and for requested layout
/// conversions that the native row stream cannot provide.
fn push_decoder_native<'a>(
    job: PngDecodeJob,
    data: Cow<'a, [u8]>,
    sink: &mut dyn zencodec::decode::DecodeRowSink,
    preferred: &[PixelFormat],
) -> Result<OutputInfo, At<CodecError>> {
    // Check progressive and truncation policy before decoding
    check_progressive_policy(&data, job.policy.as_ref()).map_err(CodecError::of)?;
    check_truncation_policy(&data, job.policy.as_ref()).map_err(CodecError::of)?;

    // Check input size limit
    let effective_limits = job.limits.as_ref().unwrap_or(&job.config.limits);
    effective_limits
        .check_input_size(data.len() as u64)
        .map_err(|e| CodecError::of(at!(PngError::LimitExceeded(e))))?;

    // Check for interlacing, layout conversion, or orientation baking — fall
    // back to full decode when row-level streaming cannot produce the output
    // directly. The shared helper drives the job's trait decode path, so it
    // yields the `At<CodecError>` envelope directly.
    let interlaced = data.len() >= 29 && data[..8] == crate::chunk::PNG_SIGNATURE && data[28] == 1;
    let output_info = if !interlaced && (!preferred.is_empty() || job.orientation.bakes()) {
        Some(zencodec::decode::DecodeJob::output_info(&job, &data)?)
    } else {
        None
    };
    let convert = output_info.as_ref().is_some_and(|output| {
        !preferred.is_empty()
            && decode_conversion_target(
                &output.native_format,
                preferred,
                zenpixels::SampleClaims::NONE,
            )
            .is_some()
    });
    let needs_orient = output_info
        .as_ref()
        .is_some_and(|output| !output.orientation_applied.is_identity());
    if interlaced || convert || needs_orient {
        return zencodec::helpers::copy_decode_to_sink(job, data, sink, preferred, |e| {
            CodecError::of(sink_error(e))
        });
    }

    push_decoder_native_noninterlaced(job, data, sink).map_err(CodecError::of)
}

/// Non-interlaced native row-streaming decode into the sink, returning the rich
/// `At<PngError>`; the caller ([`push_decoder_native`]) wraps it into the
/// `At<CodecError>` envelope.
fn push_decoder_native_noninterlaced<'a>(
    job: PngDecodeJob,
    data: Cow<'a, [u8]>,
    sink: &mut dyn zencodec::decode::DecodeRowSink,
) -> Result<OutputInfo, At<PngError>> {
    // Build effective config (limits + policy)
    let limits = job.limits.as_ref().unwrap_or(&job.config.limits);
    let png_config = PngDecodeConfig {
        max_pixels: limits.max_pixels,
        max_memory_bytes: limits.max_memory_bytes,
        skip_decompression_checksum: true,
        skip_critical_chunk_crc: true,
        max_threads: decode_threads(limits.threading()),
        collect_unknown_chunks: false,
        alloc_pref: limits.prefer_fallible_allocations,
    };
    let png_config = apply_decode_policy(png_config, job.policy.as_ref());

    let pulse: &dyn how_far::Pulse = match &job.stop {
        Some(s) => s,
        None => &how_far::NoPulse,
    };
    pulse.check().map_err(|e| at!(PngError::from(e)))?;

    let parsed = crate::decoder::row::parse_header(&data, &png_config)?;
    let ihdr = parsed.ihdr;
    let has_trns = parsed.ancillary.trns.is_some();
    let info = crate::decoder::build_png_info(&ihdr, &mut parsed.ancillary.clone());

    let w = ihdr.width;
    let h = ihdr.height;

    // Check max_width / max_height before requesting sink pixel buffers
    limits
        .check_dimensions(w, h)
        .map_err(|e| at!(PngError::LimitExceeded(e)))?;

    let mut image_info = convert_info(&info);
    apply_policy_to_info(&mut image_info, job.policy.as_ref());
    let icc = image_info.source_color.icc_profile;
    let descriptor = decoded_spec(
        native_output_descriptor(ihdr.color_type, ihdr.bit_depth, has_trns),
        &info,
        icc.as_ref(),
    )?;
    let metadata = decoded_row_metadata(&info, icc);

    let out_row_bytes =
        w as usize * crate::decoder::postprocess::output_bytes_per_pixel(&ihdr, &parsed.ancillary);
    if out_row_bytes != w as usize * descriptor.layout().bytes_per_pixel() {
        return Err(at!(PngError::Internal(
            zencodec::errors::InternalKind::Bug,
            alloc::format!(
                "expander row {out_row_bytes} B != descriptor row {} B",
                w as usize * descriptor.layout().bytes_per_pixel()
            )
        )));
    }

    sink.begin(w, h, descriptor.clone()).map_err(sink_error)?;
    let max_rows = sink.max_buffer_rows().get();
    macro_rules! lend_rows {
        ($y:expr, $n:expr) => {
            sink.provide_buffer_with_metadata(
                zencodec::decode::BatchMeta::final_rows($y),
                zencodec::decode::StripDimensions::new(w, $n),
                &descriptor,
                &metadata,
            )
            .map_err(sink_error)
        };
    }

    crate::error::run_single_stage(
        pulse,
        how_far::PhaseSpec::new("decode", 1, how_far::Total::Exact(u64::from(h))).units("rows"),
        |stage_pulse| -> Result<(), At<PngError>> {
            let direct_slot = if max_rows >= h {
                Some(lend_rows!(0, h)?)
            } else {
                None
            };
            if let Some(mut dst) = direct_slot
                && let Some((dst_bytes, dst_stride)) = dst.as_strided_mut()
            {
                let _ancillary = crate::decoder::direct::decode_native_into_strided(
                    data,
                    parsed,
                    dst_bytes,
                    dst_stride,
                    true,
                    &png_config,
                    stage_pulse,
                )?;
                drop(dst);
                return Ok(());
            }

            let mut reader =
                crate::decoder::row::RowDecoder::from_parsed(data, parsed, &png_config, false)?;
            let expander =
                crate::decoder::postprocess::RowExpander::new(&ihdr, reader.ancillary())?;
            let raw_row_bytes = ihdr.raw_row_bytes()?;
            let is_passthrough = expander.is_copy();

            // Large images with threads allowed: inflate on a second thread while
            // this one unfilters and expands into the sink, as `decode()` does.
            let pipelined = crate::decoder::pipeline::worth_it(&ihdr, png_config.max_threads);
            if pipelined {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let bpp = reader.bpp();
                    let mut prev = alloc::vec![0u8; raw_row_bytes];
                    let mut cur = alloc::vec![0u8; raw_row_bytes];
                    let mut first_row = true;
                    let mut expand_row = |f: &[u8], dst: &mut [u8]| -> Result<(), At<PngError>> {
                        if first_row {
                            crate::decoder::row::unfilter_first_row_from(
                                f[0],
                                &f[1..],
                                &mut cur,
                                bpp,
                            )?;
                            first_row = false;
                        } else {
                            crate::decoder::row::unfilter_row_from(
                                f[0],
                                &f[1..],
                                &mut cur,
                                &prev,
                                bpp,
                            )?;
                        }
                        expander.expand(&cur, &mut dst[..out_row_bytes]);
                        core::mem::swap(&mut cur, &mut prev);
                        Ok(())
                    };
                    reader = crate::decoder::pipeline::run_chunks(
                        reader,
                        h as usize,
                        stage_pulse,
                        |y, stride, batch| {
                            let mut rows = batch.chunks_exact(stride);
                            let mut y = y as u32;
                            while rows.len() > 0 {
                                let n = max_rows.min(rows.len() as u32);
                                let mut dst = lend_rows!(y, n)?;
                                for (r, f) in rows.by_ref().take(n as usize).enumerate() {
                                    expand_row(f, dst.row_mut(r as u32))?;
                                }
                                y += n;
                            }
                            Ok(())
                        },
                    )?;
                }
                #[cfg(target_arch = "wasm32")]
                unreachable!("pipeline::worth_it is false on wasm32");
            } else {
                let observe = stage_pulse.may_report() || stage_pulse.may_stop();
                let row_pace = (u64::from(h) / 32).clamp(1, 16);
                let mut paced = how_far::Paced::new(stage_pulse, row_pace);
                let mut prev =
                    alloc::vec![0; if is_passthrough && h > 1 { raw_row_bytes } else { 0 }];
                let mut y = 0;
                while y < h {
                    let n = max_rows.min(h - y);
                    let mut dst = lend_rows!(y, n)?;
                    for r in 0..n {
                        let row = &mut dst.row_mut(r)[..out_row_bytes];
                        let truncated = || {
                            at!(PngError::Truncated(alloc::format!(
                                "image data ends at row {}",
                                y + r
                            )))
                        };
                        if is_passthrough {
                            if y == 0 && r == 0 {
                                reader
                                    .next_first_raw_row_direct_with_pulse(row, stage_pulse)
                                    .ok_or_else(truncated)??;
                            } else {
                                reader
                                    .next_raw_row_direct_with_pulse(row, &prev, stage_pulse)
                                    .ok_or_else(truncated)??;
                            }
                            if h > 1 {
                                prev.copy_from_slice(row);
                            }
                        } else {
                            let raw = reader
                                .next_raw_row_with_pulse(stage_pulse)
                                .ok_or_else(truncated)??;
                            expander.expand(raw, row);
                        }
                        if observe {
                            paced.step(1).map_err(|e| at!(PngError::from(e)))?;
                        }
                    }
                    y += n;
                }
                if observe {
                    paced.finish().map_err(|e| at!(PngError::from(e)))?;
                }
            }

            // The pipeline drained the stream already (as `decode()`).
            if !pipelined {
                reader.finish_stream_with_pulse(stage_pulse)?;
            }
            reader.finish_metadata();
            Ok(())
        },
    )?;
    sink.finish().map_err(sink_error)?;

    let has_alpha = descriptor.layout().order().has_alpha_slot();
    Ok(OutputInfo::full_decode(w, h, descriptor).with_alpha(has_alpha))
}

// ── PngStreamingDecoder ──────────────────────────────────────────────

/// Output bytes [`PngStreamingDecoder`] returns per `next_batch` (at least
/// one row): batching amortizes the per-call cost, which made 64 px decodes
/// 13% and 1-bit 1024 px decodes 41% slower one row at a time.
const STREAM_BATCH_BYTES: usize = 32 * 1024;

/// Where [`PngStreamingDecoder`] gets its unfiltered rows.
enum StreamRows<'a> {
    /// Inflate and unfilter on the caller's thread.
    Serial(Box<crate::decoder::row::RowDecoder<'a>>),
    /// Large image, threads allowed: a second thread inflates (the input is
    /// owned for it, copied if it was borrowed); rows are unfiltered here.
    #[cfg(not(target_arch = "wasm32"))]
    Piped {
        piped: crate::decoder::pipeline::Piped,
        prev: Vec<u8>,
        cur: Vec<u8>,
        bpp: usize,
    },
}

/// Pull-based streaming PNG decoder implementing [`StreamingDecode`](zencodec::decode::StreamingDecode).
///
/// Yields batches of post-processed rows (about 32 KiB, at least one row)
/// per `next_batch()` call, backed by
/// [`RowDecoder`](crate::decoder::row::RowDecoder). Only non-interlaced
/// PNGs are supported; interlaced images are rejected at construction.
pub struct PngStreamingDecoder<'a> {
    rows: StreamRows<'a>,
    info: ImageInfo,
    descriptor: PixelFormat,
    /// Post-processed rows of one batch (`batch_rows` × `row_pitch`), reused
    /// across calls.
    row_buf: crate::decoder::postprocess::OutBuf,
    row_metadata: zencodec::decode::RowMetadata,
    /// The last unfiltered row of the previous batch (copy formats unfilter
    /// the next batch's first row against it).
    prev_buf: Vec<u8>,
    /// Bytes per output row in `row_buf`.
    row_pitch: usize,
    /// Rows per `next_batch` (about [`STREAM_BATCH_BYTES`] of output).
    batch_rows: usize,
    /// Raw row → output row conversion, built once.
    expander: crate::decoder::postprocess::RowExpander,
    /// Current row index (y coordinate).
    y: u32,
    width: u32,
    height: u32,
    /// Cooperative cancellation token, checked per-row in `next_batch()`.
    stop: Option<zencodec::SharedPulse>,
}

impl<'a> PngStreamingDecoder<'a> {
    fn new(
        data: Cow<'a, [u8]>,
        config: &PngDecoderConfig,
        stop: Option<zencodec::SharedPulse>,
        limits: Option<&ResourceLimits>,
        policy: Option<&zencodec::decode::DecodePolicy>,
        orientation: zencodec::OrientationHint,
        _preferred: &[PixelFormat],
    ) -> Result<Self, At<PngError>> {
        // Check progressive and truncation policy before the structural
        // interlace rejection
        check_progressive_policy(&data, policy)?;
        check_truncation_policy(&data, policy)?;

        // Reject interlaced PNGs — Adam7 requires full-canvas buffering
        if data.len() >= 29 && data[..8] == crate::chunk::PNG_SIGNATURE && data[28] == 1 {
            return Err(at!(PngError::from(
                zencodec::UnsupportedOperation::RowLevelDecode
            )));
        }

        let cancel: &dyn enough::Stop = match &stop {
            Some(s) => s,
            None => &how_far::NoPulse,
        };
        cancel.check().map_err(|e| at!(PngError::from(e)))?;

        let effective_limits = limits.unwrap_or(&config.limits);
        // Check input size limit
        effective_limits
            .check_input_size(data.len() as u64)
            .map_err(|e| at!(PngError::LimitExceeded(e)))?;
        let png_config = PngDecodeConfig {
            max_pixels: effective_limits.max_pixels,
            max_memory_bytes: effective_limits.max_memory_bytes,
            skip_decompression_checksum: true,
            skip_critical_chunk_crc: true,
            max_threads: decode_threads(effective_limits.threading()),
            collect_unknown_chunks: false,
            alloc_pref: effective_limits.prefer_fallible_allocations,
        };
        let png_config = apply_decode_policy(png_config, policy);

        // Probe before moving data into RowDecoder (probe only needs &[u8]),
        // with the decode's own CRC policy.
        let probe_info = crate::decoder::probe_png_with(&data, png_config.skip_critical_chunk_crc)?;
        let mut info = convert_info(&probe_info);
        apply_policy_to_info(&mut info, policy);
        if orientation.bakes() {
            let resolved = resolve_orientation(orientation, info.orientation);
            if !resolved.is_identity() {
                return Err(at!(PngError::from(
                    zencodec::UnsupportedOperation::RowLevelDecode
                )));
            }
            info = report_probe_for_hint(info, orientation);
        }

        // Large images with threads allowed inflate on a second thread, which
        // needs the input owned.
        // `Piped::spawn` and its thread code are never instantiated on wasm32.
        #[cfg(not(target_arch = "wasm32"))]
        let piped = data.len() >= 29
            && crate::chunk::ihdr::Ihdr::parse_fields(&data[16..29])
                .is_ok_and(|i| crate::decoder::pipeline::worth_it(&i, png_config.max_threads));
        #[cfg(target_arch = "wasm32")]
        let piped = false;
        let (serial, owned) = if piped {
            let owned: crate::decoder::row::RowDecoder<'static> =
                crate::decoder::row::RowDecoder::new_ignore_warnings(
                    Cow::Owned(data.into_owned()),
                    &png_config,
                )?;
            (None, Some(owned))
        } else {
            (
                Some(crate::decoder::row::RowDecoder::new_ignore_warnings(
                    data,
                    &png_config,
                )?),
                None,
            )
        };
        let reader: &crate::decoder::row::RowDecoder<'_> = match (&serial, &owned) {
            (Some(r), _) => r,
            (_, Some(r)) => r,
            (None, None) => unreachable!("one reader is built"),
        };
        let ihdr = *reader.ihdr();
        let has_trns = reader.ancillary().trns.is_some();

        let w = ihdr.width;
        let h = ihdr.height;

        // Check max_width / max_height before allocating pixel buffers
        effective_limits
            .check_dimensions(w, h)
            .map_err(|e| at!(PngError::LimitExceeded(e)))?;

        let descriptor = decoded_spec_for_policy(
            native_output_descriptor(ihdr.color_type, ihdr.bit_depth, has_trns),
            &probe_info,
            policy,
        )?;

        let expander = crate::decoder::postprocess::RowExpander::new(&ihdr, reader.ancillary())?;
        let out_row_bytes =
            (w as usize * descriptor.layout().bytes_per_pixel()).max(expander.out_row_bytes());
        let batch_rows = (STREAM_BATCH_BYTES / out_row_bytes.max(1)).clamp(1, h.max(1) as usize);

        let rows = match (serial, owned) {
            (Some(reader), _) => StreamRows::Serial(Box::new(reader)),
            #[cfg(not(target_arch = "wasm32"))]
            (_, Some(reader)) => {
                let raw = if expander.is_copy() {
                    0
                } else {
                    ihdr.raw_row_bytes()?
                };
                let bpp = reader.bpp();
                StreamRows::Piped {
                    piped: crate::decoder::pipeline::Piped::spawn(reader, h as usize),
                    prev: alloc::vec![0u8; raw],
                    cur: alloc::vec![0u8; raw],
                    bpp,
                }
            }
            #[cfg(target_arch = "wasm32")]
            (_, Some(_)) => unreachable!("owned reader is never built on wasm32"),
            (None, None) => unreachable!("one reader is built"),
        };

        let row_metadata = decoded_row_metadata(&probe_info, info.source_color.icc_profile.clone());
        Ok(Self {
            rows,
            info,
            row_buf: crate::decoder::postprocess::OutBuf::alloc(
                png_config.alloc_pref,
                batch_rows * out_row_bytes,
                descriptor.layout().sample() == SampleType::U16,
            )?,
            descriptor,
            row_metadata,
            prev_buf: alloc::vec![0u8; if expander.is_copy() { ihdr.raw_row_bytes()? } else { 0 }],
            row_pitch: out_row_bytes,
            batch_rows,
            expander,
            y: 0,
            width: w,
            height: h,
            stop,
        })
    }
}

impl zencodec::decode::StreamingDecode for PngStreamingDecoder<'_> {
    type Error = At<CodecError>;

    fn next_batch(&mut self) -> Result<Option<(u32, PixelView<'_>)>, At<CodecError>> {
        self.next_batch_inner().map_err(CodecError::of)
    }

    fn info(&self) -> &ImageInfo {
        &self.info
    }
}

impl PngStreamingDecoder<'_> {
    fn next_batch_inner(&mut self) -> Result<Option<(u32, PixelView<'_>)>, At<PngError>> {
        if self.y >= self.height {
            return Ok(None);
        }

        let pulse: &dyn how_far::Pulse = match self.stop {
            Some(ref s) => s,
            None => &how_far::NoPulse,
        };
        // Check cooperative cancellation per batch
        pulse.check().map_err(|e| at!(PngError::from(e)))?;

        let y = self.y;
        let pitch = self.row_pitch;
        let n = self.batch_rows.min((self.height - y) as usize);
        let last_batch = y as usize + n == self.height as usize;
        let truncated = |row: usize| {
            at!(PngError::Truncated(alloc::format!(
                "image data ends at row {row}"
            )))
        };
        let copy = self.expander.is_copy();
        let row_buf = self.row_buf.bytes_mut();
        match &mut self.rows {
            StreamRows::Serial(reader) if copy => {
                // Output rows are the unfiltered rows: unfilter straight into
                // the batch against the row above (one copy out of the
                // decompressor, no expander pass).
                let raw = self.prev_buf.len();
                for r in 0..n {
                    let (done, rest) = row_buf.split_at_mut(r * pitch);
                    let prev = if r == 0 {
                        &self.prev_buf[..]
                    } else {
                        &done[(r - 1) * pitch..(r - 1) * pitch + raw]
                    };
                    match reader.next_raw_row_direct_with_pulse(&mut rest[..raw], prev, pulse) {
                        Some(Ok(())) => {}
                        Some(Err(e)) => return Err(e),
                        None => return Err(truncated(y as usize + r)),
                    }
                }
                self.prev_buf
                    .copy_from_slice(&row_buf[(n - 1) * pitch..(n - 1) * pitch + raw]);
                if last_batch {
                    // Reach the zlib footer so strict mode verifies the Adler-32.
                    reader.finish_stream_with_pulse(pulse)?;
                }
            }
            StreamRows::Serial(reader) => {
                for r in 0..n {
                    let raw = match reader.next_raw_row_with_pulse(pulse) {
                        Some(Ok(row)) => row,
                        Some(Err(e)) => return Err(e),
                        None => return Err(truncated(y as usize + r)),
                    };
                    self.expander
                        .expand(raw, &mut row_buf[r * pitch..(r + 1) * pitch]);
                }
                if last_batch {
                    // Reach the zlib footer so strict mode verifies the Adler-32.
                    reader.finish_stream_with_pulse(pulse)?;
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            StreamRows::Piped { piped, bpp, .. } if copy => {
                let raw = self.prev_buf.len();
                for r in 0..n {
                    let f = piped.next_row()?;
                    let (done, rest) = row_buf.split_at_mut(r * pitch);
                    let prev = if r == 0 {
                        &self.prev_buf[..]
                    } else {
                        &done[(r - 1) * pitch..(r - 1) * pitch + raw]
                    };
                    crate::decoder::row::unfilter_row_from(
                        f[0],
                        &f[1..1 + raw],
                        &mut rest[..raw],
                        prev,
                        *bpp,
                    )?;
                }
                self.prev_buf
                    .copy_from_slice(&row_buf[(n - 1) * pitch..(n - 1) * pitch + raw]);
                if last_batch {
                    // The producer drained the zlib stream (strict mode
                    // verifies the Adler-32 there).
                    piped.finish()?;
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            StreamRows::Piped {
                piped,
                prev,
                cur,
                bpp,
            } => {
                for r in 0..n {
                    let f = piped.next_row()?;
                    crate::decoder::row::unfilter_row_from(f[0], &f[1..], cur, prev, *bpp)?;
                    self.expander
                        .expand(cur, &mut row_buf[r * pitch..(r + 1) * pitch]);
                    core::mem::swap(cur, prev);
                }
                if last_batch {
                    // The producer drained the zlib stream (strict mode
                    // verifies the Adler-32 there).
                    piped.finish()?;
                }
            }
        }
        self.y += n as u32;
        how_far::ProgressExt::step(pulse, n as u64).map_err(|e| at!(PngError::from(e)))?;

        // `row_buf`/`pitch`/`descriptor` are all internal state this decoder
        // set up itself (not caller-supplied), so a construction failure here
        // is a broken invariant in our own row-buffer sizing, not a caller fault.
        let slice = PixelView::new(
            &row_buf[..n * pitch],
            self.width,
            n as u32,
            pitch,
            &self.descriptor,
        )
        .map_err(|e| {
            e.map_error(|e| {
                PngError::Internal(
                    zencodec::errors::InternalKind::Bug,
                    alloc::format!("pixel slice: {e}"),
                )
            })
            .at()
            .at_crate(crate::at_crate_info())
        })?;

        Ok(Some((y, self.row_metadata.attach(slice))))
    }
}

// ── PngAnimationFrameDecoder ──────────────────────────────────────────────

/// APNG frame-by-frame decoder implementing [`AnimationFrameDecoder`](zencodec::decode::AnimationFrameDecoder).
///
/// Yields composited full-canvas frames. The returned [`AnimationFrame`] borrows
/// the decoder's internal canvas buffer; calling `render_next_frame()` again
/// invalidates the previous borrow.
pub struct PngAnimationFrameDecoder {
    /// Owned copy of the PNG file data.
    file_data: Vec<u8>,
    /// Image info for all frames.
    info: ImageInfo,
    /// Saved decoder state for O(1) resumption between frames.
    decoder_state: crate::decoder::apng::ApngDecoderState,
    /// Preferred output pixel formats for format negotiation.
    preferred: Vec<PixelFormat>,
    /// Internal canvas buffer holding the last rendered frame's pixels.
    canvas: Option<PixelBuf>,
    frame_spec: Option<PixelFormat>,
    /// Cooperative cancellation token from the decode job.
    stop: Option<zencodec::SharedPulse>,
    /// First frame index to yield (skip earlier frames, but still decode them
    /// because APNG compositing depends on prior frames).
    start_frame_index: u32,
    /// Number of frames decoded so far (used to track position vs `start_frame_index`).
    frames_decoded: u32,
    /// Resource limits enforced across animation frames (`max_total_pixels`, `max_animation_ms`).
    limits: ResourceLimits,
    /// Cumulative decoded canvas pixels across all decoded frames.
    cumulative_pixels: u64,
    /// Cumulative decoded animation duration in milliseconds across all decoded frames.
    cumulative_duration_ms: u64,
    compositor: crate::decoder::apng::ApngCompositor,
    failed: bool,
    native_info: crate::decode::PngInfo,
    row_metadata: zencodec::decode::RowMetadata,
}

impl PngAnimationFrameDecoder {
    fn new(
        data: Cow<'_, [u8]>,
        limits: &ResourceLimits,
        stop: Option<zencodec::SharedPulse>,
        policy: Option<&zencodec::decode::DecodePolicy>,
        preferred: &[PixelFormat],
        start_frame_index: u32,
    ) -> Result<Self, At<PngError>> {
        check_progressive_policy(&data, policy)?;
        check_truncation_policy(&data, policy)?;
        let probe_info = crate::decode::probe(&data)?;
        limits
            .check_dimensions(probe_info.width, probe_info.height)
            .map_err(|e| at!(PngError::LimitExceeded(e)))?;
        let mut image_info = convert_info(&probe_info);
        apply_policy_to_info(&mut image_info, policy);

        let decode_config = apply_decode_policy(
            PngDecodeConfig {
                max_pixels: limits.max_pixels,
                max_memory_bytes: limits.max_memory_bytes,
                skip_decompression_checksum: true,
                skip_critical_chunk_crc: true,
                max_threads: decode_threads(limits.threading()),
                collect_unknown_chunks: false,
                alloc_pref: limits.prefer_fallible_allocations,
            },
            policy,
        );

        // Create ApngDecoder once and save its state for O(1) resumption.
        let decoder = crate::decoder::apng::ApngDecoder::new(&data, &decode_config)?;
        limits
            .check_frames(decoder.num_frames)
            .map_err(|e| at!(PngError::LimitExceeded(e)))?;
        let compositor = crate::decoder::apng::ApngCompositor::new(decoder.ihdr(), &decode_config)?;
        let decoder_state = decoder.save_state();
        let file_data = match data {
            Cow::Owned(bytes) => bytes,
            Cow::Borrowed(bytes) => {
                let mut copy = crate::alloc_util::vec_with_capacity(
                    decode_config.alloc_pref,
                    true,
                    bytes.len(),
                )?;
                copy.extend_from_slice(bytes);
                copy
            }
        };

        let row_metadata =
            decoded_row_metadata(&probe_info, image_info.source_color.icc_profile.clone());
        Ok(Self {
            file_data,
            info: image_info,
            decoder_state,
            preferred: preferred.to_vec(),
            canvas: None,
            frame_spec: None,
            stop,
            start_frame_index,
            frames_decoded: 0,
            limits: *limits,
            cumulative_pixels: 0,
            cumulative_duration_ms: 0,
            compositor,
            failed: false,
            native_info: probe_info,
            row_metadata,
        })
    }
}

impl zencodec::decode::AnimationFrameDecoder for PngAnimationFrameDecoder {
    type Error = At<CodecError>;

    fn wrap_sink_error(err: zencodec::decode::SinkError) -> At<CodecError> {
        CodecError::of(sink_error(err))
    }

    fn info(&self) -> &ImageInfo {
        &self.info
    }

    fn frame_count(&self) -> Option<u32> {
        Some(self.decoder_state.num_frames)
    }

    fn loop_count(&self) -> Option<u32> {
        Some(self.decoder_state.num_plays)
    }

    fn render_next_frame_to_sink(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
        sink: &mut dyn zencodec::decode::DecodeRowSink,
    ) -> Result<Option<OutputInfo>, At<CodecError>> {
        zencodec::helpers::copy_frame_to_sink(self, pulse, sink)
    }

    fn render_next_frame(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Option<AnimationFrame<'_>>, At<CodecError>> {
        if self.failed {
            return Err(CodecError::of(at!(PngError::InvalidState(
                "APNG decoder failed during a prior frame".into()
            ))));
        }
        let own = self.stop.clone();
        let combined = CombinedPulse::new(own.as_ref(), pulse);
        let active = combined.as_pulse();
        active
            .check()
            .map_err(|e| CodecError::of(at!(PngError::from(e))))?;
        loop {
            let frame_pixels = u64::from(self.native_info.width)
                .saturating_mul(u64::from(self.native_info.height));
            let next_total_pixels = self.cumulative_pixels.saturating_add(frame_pixels);
            if self.decoder_state.current_frame < self.decoder_state.num_frames {
                self.limits
                    .check_total_pixels(next_total_pixels)
                    .map_err(|e| {
                        self.failed = true;
                        CodecError::of(at!(PngError::LimitExceeded(e)))
                    })?;
            }

            // Restore decoder from saved state (O(1), no re-scanning)
            let mut decoder = crate::decoder::apng::ApngDecoder::from_state(
                &self.file_data,
                self.decoder_state.clone(),
            );

            self.failed = true;
            let raw = match decoder
                .next_frame_with_pulse(active)
                .map_err(CodecError::of)?
            {
                Some(f) => f,
                None => {
                    self.failed = false;
                    return Ok(None);
                }
            };

            let frame_ms = apng_delay_ms(raw.fctl.delay_num, raw.fctl.delay_den);
            let next_duration_ms = self.cumulative_duration_ms.saturating_add(frame_ms);
            self.limits
                .check_animation_ms(next_duration_ms)
                .map_err(|e| CodecError::of(at!(PngError::LimitExceeded(e))))?;

            // Disposal and blending apply even to frames skipped by the caller.
            self.compositor
                .render(&raw, active)
                .map_err(CodecError::of)?;

            // Save updated state (chunk_pos / current_frame advanced)
            let idx = self.decoder_state.current_frame;
            self.decoder_state = decoder.save_state();
            self.frames_decoded += 1;
            self.cumulative_pixels = next_total_pixels;
            self.cumulative_duration_ms = next_duration_ms;

            // Skip frames before start_frame_index. We must still decode them
            // (not skip) because APNG compositing depends on prior frame disposal
            // and blending, but we don't yield them to the caller.
            if idx < self.start_frame_index {
                self.failed = false;
                continue;
            }

            let denominator = if raw.fctl.delay_den == 0 {
                100
            } else {
                u32::from(raw.fctl.delay_den)
            };
            let duration =
                zencodec::animation::FrameDuration::new(u64::from(raw.fctl.delay_num), denominator)
                    .expect("APNG denominator normalized to a positive value");

            let icc = self.info.source_color.icc_profile.clone();
            let spec = decoded_spec(
                self.compositor.canvas().format().clone(),
                &self.native_info,
                icc.as_ref(),
            )
            .map_err(CodecError::of)?;
            let mut canvas_claims = zenpixels::SampleClaims::NONE;
            if !self.preferred.is_empty()
                && self
                    .preferred
                    .iter()
                    .all(|f| !f.layout().order().has_alpha_slot())
                && view_is_all_opaque(&self.compositor.canvas().as_view())
            {
                canvas_claims = canvas_claims.with_all_opaque(true);
            }
            self.canvas =
                if decode_conversion_target(&spec, &self.preferred, canvas_claims).is_none() {
                    None
                } else {
                    let pixels = self.compositor.copy_canvas().map_err(CodecError::of)?;
                    let mut pixels = tag_decoded_pixels(pixels, &self.native_info, icc)
                        .map_err(CodecError::of)?;
                    if canvas_claims.all_opaque {
                        pixels.assume_claims(pixels.attached_claims().with_all_opaque(true));
                    }
                    Some(negotiate_and_convert(pixels, &self.preferred))
                };
            self.frame_spec = Some(spec);
            let pixel_slice = if let Some(canvas) = &self.canvas {
                canvas.as_view()
            } else {
                let view = self.compositor.canvas().as_view();
                let spec_ref = self.frame_spec.as_ref().expect("set above");
                let view = view
                    .with_format(spec_ref)
                    .map_err(|e| CodecError::of(crate::error::invalid_buffer(e)))?;
                self.row_metadata.attach(view)
            };
            self.failed = false;
            let frame = AnimationFrame::with_duration(pixel_slice, duration, idx);

            return Ok(Some(frame));
        }
    }
}

// ── Pixel format negotiation ─────────────────────────────────────────

use rgb::{Gray, Rgb, Rgba};
use zenpixels::GrayAlpha16;
use zenpixels::{ChannelOrder, PixelBuf, SampleType};
fn view_is_all_opaque(view: &PixelView<'_>) -> bool {
    let layout = view.format().layout();
    if !layout.order().has_alpha_slot()
        || view.format().color().alpha() == AlphaMode::Opaque
        || view.attached_claims().all_opaque
    {
        return true;
    }
    if !layout.packing().is_full() {
        return false;
    }
    let channels = layout.channels();
    let alpha_idx = match layout.order() {
        ChannelOrder::Rgba | ChannelOrder::Bgra | ChannelOrder::GrayAlpha => channels - 1,
        _ => return false,
    };
    let w = view.width() as usize;
    match layout.sample() {
        SampleType::U8 => (0..view.height()).all(|y| {
            view.row(y)[..w * channels]
                .chunks_exact(channels)
                .all(|px| px[alpha_idx] == u8::MAX)
        }),
        SampleType::U16 => (0..view.height()).all(|y| {
            bytemuck::cast_slice::<u8, u16>(&view.row(y)[..w * channels * 2])
                .chunks_exact(channels)
                .all(|px| px[alpha_idx] == u16::MAX)
        }),
        _ => false,
    }
}

fn negotiate_and_convert(mut pixels: PixelBuf, preferred: &[PixelFormat]) -> PixelBuf {
    if !pixels.attached_claims().all_opaque
        && !preferred.is_empty()
        && preferred
            .iter()
            .all(|f| !f.layout().order().has_alpha_slot())
        && view_is_all_opaque(&pixels.as_view())
    {
        pixels.assume_claims(pixels.attached_claims().with_all_opaque(true));
    }
    let Some(target) =
        decode_conversion_target(pixels.format(), preferred, pixels.attached_claims())
    else {
        return pixels;
    };
    let source = pixels.format();
    let alpha =
        if target.layout().order().has_alpha_slot() && !source.layout().order().has_alpha_slot() {
            AlphaMode::Opaque
        } else {
            target.color().alpha()
        };
    let color = if source.layout().order().is_gray_family()
        == target.layout().order().is_gray_family()
        && target.layout().sample() != SampleType::F32
    {
        source.color().clone().with_alpha(alpha)
    } else {
        target.color().clone().with_alpha(alpha)
    };
    let Ok(target) = PixelFormat::new(target.layout(), color) else {
        return pixels;
    };
    convert_to_with_policy(
        &pixels,
        target,
        &zenpixels_convert::ConvertPolicy::codec_fit().with_source_claims(pixels.attached_claims()),
    )
    .unwrap_or(pixels)
}

fn decode_conversion_target(
    source: &PixelFormat,
    preferred: &[PixelFormat],
    claims: zenpixels::SampleClaims,
) -> Option<PixelFormat> {
    zencodec::decode::negotiate_decode_target(
        source,
        preferred,
        DECODE_DESCRIPTORS,
        claims,
        zencodec::decode::DecodeNegotiationPolicy::PreferLosslessThenRequested,
    )
}

fn convert_to_with_policy(
    pixels: &PixelBuf,
    spec: PixelFormat,
    policy: &zenpixels_convert::ConvertPolicy,
) -> Result<PixelBuf, At<zenpixels_convert::ConvertError>> {
    zenpixels_convert::PixelPlan::convert_with_peak(
        &pixels.as_view(),
        &spec,
        policy,
        zenpixels::PeakSource::Declared,
    )
}

pub(crate) fn convert_to(
    pixels: &PixelBuf,
    spec: PixelFormat,
) -> Result<PixelBuf, At<zenpixels_convert::ConvertError>> {
    convert_to_with_policy(
        pixels,
        spec,
        &zenpixels_convert::ConvertPolicy::permissive(),
    )
}

fn to_rgb8(pixels: PixelBuf) -> imgref::ImgVec<Rgb<u8>> {
    to_imgvec(pixels, PixelFormat::RGB8_SRGB)
}

fn to_rgba8(pixels: PixelBuf) -> imgref::ImgVec<Rgba<u8>> {
    to_imgvec(pixels, PixelFormat::RGBA8_SRGB)
}

fn to_gray8(pixels: PixelBuf) -> imgref::ImgVec<Gray<u8>> {
    to_imgvec(pixels, PixelFormat::GRAY8_SRGB)
}

fn to_bgra8(pixels: PixelBuf) -> imgref::ImgVec<rgb::alt::BGRA<u8>> {
    to_imgvec(pixels, PixelFormat::BGRA8_SRGB)
}

fn to_imgvec<P: zenpixels::PixelElement>(pixels: PixelBuf, spec: PixelFormat) -> imgref::ImgVec<P> {
    let pixels = if pixels.format().layout() == spec.layout() {
        pixels
    } else {
        // These typed convenience methods return numeric samples without a
        // color descriptor. Work on the existing codes in the native layout.
        let input = crate::pixel::default_spec(pixels.format().layout());
        let pixels = pixels.relabel_format(input).expect("same native layout");
        convert_to(&pixels, spec).expect("native PNG layout conversion")
    };
    pixels.into_imgvec().expect("converted PNG layout")
}

// ── Helpers ──────────────────────────────────────────────────────────

fn convert_info(info: &crate::decode::PngInfo) -> ImageInfo {
    let mut zi = ImageInfo::new(info.width, info.height, ImageFormat::Png);
    if info.has_alpha {
        zi = zi.with_alpha(true);
    }
    zi = zi.with_sequence(info.sequence.clone());
    zi = zi.with_bit_depth(info.bit_depth);
    // PNG color_type → channel count: 0=gray→1, 2=rgb→3, 3=expanded palette→3/4, 4=gray+alpha→2, 6=rgba→4
    let channel_count = match info.color_type {
        0 => 1,
        2 => 3,
        3 if info.has_alpha => 4,
        3 => 3,
        4 => 2,
        6 => 4,
        _ => 1,
    };
    zi = zi.with_channel_count(channel_count);
    // Map pHYs data to resolution
    if let (Some(ppx), Some(ppy)) = (info.pixels_per_unit_x, info.pixels_per_unit_y) {
        let unit = match info.phys_unit {
            Some(crate::decode::PhysUnit::Meter) => zencodec::ResolutionUnit::Meter,
            _ => zencodec::ResolutionUnit::Unknown,
        };
        zi = zi.with_resolution(zencodec::Resolution {
            x: ppx as f64,
            y: ppy as f64,
            unit,
        });
    }
    if let Some(ref icc) = info.icc_profile {
        zi = zi.with_icc_profile(icc.clone());
    }
    if let Some(ref exif) = info.exif {
        // Report the stored EXIF Orientation tag. The preserve path surfaces it
        // verbatim; the bake path resolves it via `OrientationHint` before
        // returning `ImageInfo`.
        if let Some(orientation) = zencodec::helpers::parse_exif_orientation(exif) {
            zi = zi.with_orientation(orientation);
        }
        zi = zi.with_exif(exif.clone());
    }
    if let Some(ref xmp) = info.xmp {
        zi = zi.with_xmp(xmp.clone());
    }
    if let Some(cicp) = info.cicp {
        zi = zi.with_cicp(cicp);
        zi = zi.with_color_authority(zencodec::color::ColorAuthority::Cicp);
    }
    if let Some(clli) = info.content_light_level {
        zi = zi.with_content_light_level(clli);
    }
    if let Some(mdcv) = info.mastering_display {
        zi = zi.with_mastering_display(mdcv);
    }
    zi = zi.with_progressive(info.interlaced);
    zi
}

/// Resolve the net [`zencodec::Orientation`] to bake into stored pixels for a
/// given [`zencodec::OrientationHint`] and the image's intrinsic EXIF
/// orientation.
fn resolve_orientation(
    hint: zencodec::OrientationHint,
    intrinsic: zencodec::Orientation,
) -> zencodec::Orientation {
    match hint {
        zencodec::OrientationHint::Preserve => zencodec::Orientation::Identity,
        zencodec::OrientationHint::Correct => intrinsic,
        zencodec::OrientationHint::ExactTransform(t) => t,
        zencodec::OrientationHint::CorrectAndTransform(t) => intrinsic.then(t),
        _ => zencodec::Orientation::Identity,
    }
}

/// Rewrite a probed [`ImageInfo`] to match what a decode with `hint` produces.
fn report_probe_for_hint(mut info: ImageInfo, hint: zencodec::OrientationHint) -> ImageInfo {
    if !hint.bakes() {
        return info;
    }
    let resolved = resolve_orientation(hint, info.orientation);
    let (ow, oh) = resolved.output_dimensions(info.width, info.height);
    info.width = ow;
    info.height = oh;
    info.with_orientation(zencodec::Orientation::Identity)
}

/// A minimal EXIF (TIFF) blob holding only `orientation`.
fn orientation_exif(orientation: zencodec::Orientation) -> alloc::sync::Arc<[u8]> {
    let mut exif = zenmeta::exif::Exif::new(zenmeta::exif::TextEncoding::Ascii);
    exif.set_orientation(orientation);
    exif.to_bytes().into()
}

/// Apply encode policy to resolve color emission.
///
/// Reconciles the color carriers (`cicp` / `icc_profile`) via
/// [`zencodec::color::resolve_color_emit`] under the policy's
/// [`ColorEmitPolicy`](zencodec::ColorEmitPolicy). Returns `Ok(None)` if no
/// metadata was provided.
///
/// Typed input passes color binding before emission. At job admission and on
/// the raw authoring API, the supplied metadata describes the intended samples.
/// `channel_count` distinguishes gray from RGB when the layout is known.
fn apply_encode_policy(
    metadata: Option<&Metadata>,
    policy: Option<&zencodec::encode::EncodePolicy>,
    channel_count: Option<u8>,
    native_cicp: Option<zencodec::Cicp>,
) -> Result<Option<Metadata>, At<PngError>> {
    let Some(meta) = metadata else {
        return Ok(None);
    };
    let mut filtered = meta.clone();

    // PNG carries orientation only in eXIf. A field-only orientation (no EXIF
    // blob: a caller-set field, or a format whose orientation is a container
    // property) gets a minimal EXIF holding just the tag.
    if filtered.orientation != zencodec::Orientation::Identity && filtered.exif.is_none() {
        filtered.exif = Some(orientation_exif(filtered.orientation));
    }

    let color_policy = policy
        .map(|p| p.resolve_color(zencodec::ColorEmitPolicy::Balanced))
        .unwrap_or(zencodec::ColorEmitPolicy::Balanced);
    let forbid_icc = matches!(color_policy.fields().icc, zencodec::IccRetention::Drop);

    // A native cICP can describe the samples without going through metadata
    // policy. Resolve an explicit metadata carrier when there is one.
    if filtered.icc_profile.is_some() || filtered.cicp.is_some() {
        let mut src = zencodec::SourceColor::default();
        let mut verbatim_cicp = None;
        let gray = matches!(channel_count, Some(1 | 2));
        let color = if let Some(profile) = &filtered.icc_profile {
            let channels = match zenpixels::IccColorSpace::from_icc(profile) {
                Some(zenpixels::IccColorSpace::Gray) if channel_count.is_none() || gray => 1,
                Some(zenpixels::IccColorSpace::Rgb) if !gray => 3,
                _ => {
                    return Err(at!(PngError::InvalidInput(
                        "the metadata ICC profile does not describe the PNG channels".into(),
                    )));
                }
            };
            src = src
                .with_icc_profile(profile.clone())
                .with_color_authority(zencodec::color::ColorAuthority::Icc);
            if let Some(cicp) = filtered.cicp.or(native_cicp) {
                src = src
                    .with_cicp(cicp)
                    .with_color_authority(zencodec::color::ColorAuthority::Icc);
            }
            ColorSpace::icc(
                profile.clone(),
                channels,
                AlphaMode::None,
                zenpixels::RenderingIntent::default(),
            )
        } else {
            let cicp = filtered.cicp.expect("metadata color carrier");
            // The legacy PNG authoring API normalizes matrix coefficients to
            // RGB identity. Checked exact retention already requires matrix 0.
            let rgb_cicp = Cicp::new(
                cicp.color_primaries,
                cicp.transfer_characteristics,
                0,
                cicp.full_range,
            );
            let transfer =
                Transfer::from_cicp(cicp.transfer_characteristics).unwrap_or(Transfer::Unknown);
            let range = if cicp.full_range {
                SignalRange::Full
            } else {
                SignalRange::Narrow
            };
            let color = if gray {
                ColorSpace::gray(transfer, range, AlphaMode::None, None)
            } else {
                ColorSpace::rgb(
                    Primaries::from_cicp(cicp.color_primaries).unwrap_or(Primaries::Unknown),
                    transfer,
                    range,
                    AlphaMode::None,
                    None,
                )
            };
            let planner_cicp = if !gray && color_policy == zencodec::ColorEmitPolicy::Verbatim {
                // Several H.273 codes project to the same Transfer. The
                // resolver compares against the canonical projection; retain
                // the caller's bytes once it admits that representation.
                verbatim_cicp = Some(rgb_cicp);
                color.project_cicp().unwrap_or(rgb_cicp)
            } else {
                rgb_cicp
            };
            src = src
                .with_cicp(planner_cicp)
                .with_color_authority(zencodec::color::ColorAuthority::Cicp);
            color
        };

        let plan =
            zencodec::color::resolve_color_emit(&src, &color, &PNG_ENCODE_CAPS, color_policy)
                .map_err(|e| {
                    at!(PngError::PolicyRejected(
                        zencodec::errors::PolicyKind::Encode,
                        e.to_string()
                    ))
                })?;
        filtered.cicp = plan.cicp.map(|cicp| verbatim_cicp.unwrap_or(cicp));
        match plan.icc {
            zencodec::color::IccDisposition::KeepSource => {}
            zencodec::color::IccDisposition::SynthesizeFrom(cicp) => {
                filtered.icc_profile = synthesized_profile(
                    cicp,
                    zenpixels_convert::icc_profiles::SynthesizedIcc::for_cicp(cicp),
                )?;
            }
            zencodec::color::IccDisposition::SynthesizeGrayFrom(cicp) => {
                filtered.icc_profile = synthesized_profile(
                    cicp,
                    zenpixels_convert::icc_profiles::SynthesizedIcc::for_gray_cicp(cicp),
                )?;
            }
            zencodec::color::IccDisposition::Drop => filtered.icc_profile = None,
            _ => {
                return Err(at!(PngError::PolicyRejected(
                    zencodec::errors::PolicyKind::Encode,
                    "the requested ICC disposition cannot be written as PNG".into(),
                )));
            }
        }
    }

    // Forbidding the profile must not relabel the pixels: what the file still
    // carries (a cICP from the metadata or the native builder, or nothing,
    // which means sRGB) must say what the profile said. An unidentified
    // profile cannot be shown equivalent to anything.
    if forbid_icc && let Some(icc) = meta.icc_profile.as_deref() {
        let gray = matches!(channel_count, Some(1 | 2));
        let before = (Some(icc), native_cicp.or(meta.cicp));
        let after = (
            filtered.icc_profile.as_deref(),
            native_cicp.or(filtered.cicp),
        );
        if !same_meaning(before, after, gray) {
            return Err(at!(PngError::PolicyRejected(
                zencodec::errors::PolicyKind::Encode,
                "the policy forbids the ICC profile, and no carrier left in the file \
                 describes these pixels the same way"
                    .into(),
            )));
        }
    }

    Ok(Some(filtered))
}

fn synthesized_profile(
    cicp: Cicp,
    result: zenpixels_convert::icc_profiles::SynthesizedIcc,
) -> Result<Option<alloc::sync::Arc<[u8]>>, At<PngError>> {
    use zenpixels_convert::icc_profiles::SynthesizedIcc;
    match result {
        SynthesizedIcc::Profile(bytes) => Ok(Some(alloc::sync::Arc::from(bytes.as_ref()))),
        outcome => Err(at!(PngError::CmsRequired(alloc::format!(
            "no compatible ICC profile for cICP primaries {} / transfer {} ({outcome:?})",
            cicp.color_primaries,
            cicp.transfer_characteristics
        )))),
    }
}

/// Apply decode policy to control metadata extraction and strictness.
///
/// Returns adjusted `PngDecodeConfig` based on the policy.
fn apply_decode_policy(
    mut config: PngDecodeConfig,
    policy: Option<&zencodec::decode::DecodePolicy>,
) -> PngDecodeConfig {
    let Some(policy) = policy else {
        return config;
    };
    // Strict policy: enable CRC and Adler-32 verification
    if policy.strict == Some(true) {
        config.skip_critical_chunk_crc = false;
        config.skip_decompression_checksum = false;
    }
    config
}

/// Strip metadata fields from `ImageInfo` according to the decode policy.
///
/// Called after building `ImageInfo` from decoded data. When a policy flag
/// suppresses a metadata category, the corresponding field is cleared.
fn apply_policy_to_info(info: &mut ImageInfo, policy: Option<&zencodec::decode::DecodePolicy>) {
    let Some(policy) = policy else {
        return;
    };
    if !policy.resolve_icc(true) {
        info.source_color.icc_profile = None;
    }
    if !policy.resolve_exif(true) {
        info.embedded_metadata.exif = None;
    }
    if !policy.resolve_xmp(true) {
        info.embedded_metadata.xmp = None;
    }
}

/// Check whether an interlaced (progressive) PNG should be rejected by policy.
///
/// Returns `Err` if `data` contains an Adam7-interlaced PNG and policy
/// forbids progressive images.
fn check_progressive_policy(
    data: &[u8],
    policy: Option<&zencodec::decode::DecodePolicy>,
) -> Result<(), At<PngError>> {
    let Some(policy) = policy else {
        return Ok(());
    };
    if policy.resolve_progressive(true) {
        return Ok(());
    }
    // IHDR interlace byte is at offset 28 in a valid PNG file
    if data.len() >= 29 && data[..8] == crate::chunk::PNG_SIGNATURE && data[28] == 1 {
        return Err(at!(PngError::PolicyRejected(
            zencodec::errors::PolicyKind::Decode,
            "interlaced (progressive) PNG rejected by decode policy".into()
        )));
    }
    Ok(())
}

/// Refuse input that ends before IEND when the policy forbids truncated input.
///
/// PNG never returns a partial image, but a file cut after its pixel data
/// still decodes and silently loses the chunks that followed it (eXIf, iTXt
/// XMP and text may follow IDAT), and the row routes deliver rows before they
/// reach a cut inside the image data. Walking the chunk lengths first (no
/// decompression, no CRC) refuses all of these before any decoder starts.
/// Input whose chunks are complete but whose image stream ends early still
/// fails at the row where it ends, as it does without a policy.
fn check_truncation_policy(
    data: &[u8],
    policy: Option<&zencodec::decode::DecodePolicy>,
) -> Result<(), At<PngError>> {
    let forbid_truncated = policy.is_some_and(|p| p.allow_truncated == Some(false));
    let strict = policy.is_some_and(|p| p.strict == Some(true));
    if (!forbid_truncated && !strict) || !data.starts_with(&crate::chunk::PNG_SIGNATURE) {
        // Without the policy, or for input that is not PNG (the decoder
        // reports that itself), there is nothing to check here.
        return Ok(());
    }
    let mut pos = crate::chunk::PNG_SIGNATURE.len();
    while let Some(header) = data.get(pos..pos + 8) {
        let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let Some(end) = pos.checked_add(12).and_then(|p| p.checked_add(length)) else {
            break;
        };
        if end > data.len() {
            break;
        }
        if header[4..8] == *b"IEND" {
            if strict && (length != 0 || end != data.len()) {
                return Err(at!(PngError::Decode(alloc::format!(
                    "strict decode policy rejects {} trailing byte(s) after IEND (IEND length={})",
                    data.len() - end,
                    length
                ))));
            }
            return Ok(());
        }
        pos = end;
    }
    if forbid_truncated {
        return Err(at!(PngError::Truncated(alloc::format!(
            "input ends at byte {} before IEND; the decode policy refuses truncated input",
            data.len()
        ))));
    }
    Ok(())
}

// Expansion and channel reordering leave color unchanged. Float inputs
// have already been encoded with the sRGB transfer in their own primaries.
#[cfg(any(feature = "quantize", feature = "imagequant", feature = "quantette"))]
fn palette_view<'a>(
    bytes: &'a [u8],
    w: u32,
    h: u32,
    source: &PixelFormat,
) -> crate::error::Result<PixelView<'a>> {
    let color = match source.color() {
        ColorSpace::Untagged { .. } => ColorSpace::untagged(4, AlphaMode::Straight),
        color => color.clone().with_alpha(AlphaMode::Straight),
    };
    let color = if source.layout().sample() == zenpixels::SampleType::F32 {
        color.with_transfer(Transfer::Srgb)
    } else {
        color
    };
    let format =
        PixelFormat::new(SampleLayout::RGBA8, color).map_err(crate::error::invalid_buffer)?;
    PixelView::from_bytes(bytes, w, h, format).map_err(crate::error::invalid_buffer)
}

/// Get contiguous pixel bytes from a PixelView, borrowing when possible.
///
/// Returns `Cow::Borrowed` when rows are tightly packed (zero-copy),
/// `Cow::Owned` when stride padding must be stripped.
pub(crate) fn contiguous_bytes<'a>(pixels: &PixelView<'a>) -> Result<Cow<'a, [u8]>, At<PngError>> {
    pixels.to_contiguous_bytes().map_err(|e| {
        e.map_error(|e| match e {
            zenpixels::BufferError::AllocationFailed => PngError::OutOfMemory(e.to_string()),
            _ => PngError::InvalidBuffer(e.to_string()),
        })
        .at()
        .at_crate(crate::at_crate_info())
    })
}

/// Map a SampleLayout to the corresponding PNG color type and bit depth.
pub(crate) fn pixel_format_to_png(
    format: zenpixels::SampleLayout,
) -> Option<(crate::encode::ColorType, crate::encode::BitDepth)> {
    use zenpixels::SampleLayout;
    match format {
        SampleLayout::RGB8 => Some((
            crate::encode::ColorType::Rgb,
            crate::encode::BitDepth::Eight,
        )),
        SampleLayout::RGBA8 => Some((
            crate::encode::ColorType::Rgba,
            crate::encode::BitDepth::Eight,
        )),
        SampleLayout::GRAY8 => Some((
            crate::encode::ColorType::Grayscale,
            crate::encode::BitDepth::Eight,
        )),
        SampleLayout::GRAYA8 => Some((
            crate::encode::ColorType::GrayscaleAlpha,
            crate::encode::BitDepth::Eight,
        )),
        SampleLayout::GRAYA16 => Some((
            crate::encode::ColorType::GrayscaleAlpha,
            crate::encode::BitDepth::Sixteen,
        )),
        SampleLayout::RGB16 => Some((
            crate::encode::ColorType::Rgb,
            crate::encode::BitDepth::Sixteen,
        )),
        SampleLayout::RGBA16 => Some((
            crate::encode::ColorType::Rgba,
            crate::encode::BitDepth::Sixteen,
        )),
        SampleLayout::GRAY16 => Some((
            crate::encode::ColorType::Grayscale,
            crate::encode::BitDepth::Sixteen,
        )),
        // Float and BGRA are converted to 8-bit on the fly
        SampleLayout::RGBF32 => Some((
            crate::encode::ColorType::Rgb,
            crate::encode::BitDepth::Eight,
        )),
        SampleLayout::RGBAF32 => Some((
            crate::encode::ColorType::Rgba,
            crate::encode::BitDepth::Eight,
        )),
        SampleLayout::GRAYF32 => Some((
            crate::encode::ColorType::Grayscale,
            crate::encode::BitDepth::Eight,
        )),
        SampleLayout::BGRA8 => Some((
            crate::encode::ColorType::Rgba,
            crate::encode::BitDepth::Eight,
        )),
        // Rgbx8 and Bgrx8 are 4-byte layouts with undefined padding; emit 3-channel RGB.
        SampleLayout::RGBX8 | SampleLayout::BGRX8 => Some((
            crate::encode::ColorType::Rgb,
            crate::encode::BitDepth::Eight,
        )),
        _ => None,
    }
}

/// Append `rows` to `out` in PNG byte order (big-endian 16-bit, sRGB 8-bit
/// from linear f32, BGRA → RGBA, padding dropped), `row_bytes` per row.
fn append_png_rows(
    rows: &PixelView<'_>,
    row_bytes: usize,
    canvas_width: u32,
    out: &mut Vec<u8>,
) -> Result<(), At<PngError>> {
    use linear_srgb::default::{linear_to_srgb_u8_rgba_slice, linear_to_srgb_u8_slice};
    use zenpixels::SampleLayout;
    let format = rows.format().layout();
    let h = rows.height();
    for y in 0..h {
        let src = rows.row(y);
        match format {
            SampleLayout::RGB8
            | SampleLayout::RGBA8
            | SampleLayout::GRAY8
            | SampleLayout::GRAYA8 => {
                out.extend_from_slice(&src[..row_bytes]);
            }
            SampleLayout::RGB16
            | SampleLayout::RGBA16
            | SampleLayout::GRAY16
            | SampleLayout::GRAYA16 => {
                let samples: &[u16] = bytemuck::cast_slice(&src[..row_bytes]);
                for &val in samples {
                    out.extend_from_slice(&val.to_be_bytes());
                }
            }
            SampleLayout::RGBF32 | SampleLayout::GRAYF32 => {
                let floats: &[f32] = bytemuck::cast_slice(src);
                let start = out.len();
                out.resize(start + floats.len(), 0);
                linear_to_srgb_u8_slice(floats, &mut out[start..]);
            }
            SampleLayout::RGBAF32 => {
                let floats: &[f32] = bytemuck::cast_slice(src);
                let start = out.len();
                out.resize(start + floats.len(), 0);
                linear_to_srgb_u8_rgba_slice(floats, &mut out[start..]);
            }
            SampleLayout::BGRA8 => {
                for c in src.as_chunks::<4>().0 {
                    out.extend_from_slice(&[c[2], c[1], c[0], c[3]]);
                }
            }
            SampleLayout::RGBX8 => {
                let row_pixels = canvas_width as usize;
                for c in src.as_chunks::<4>().0.iter().take(row_pixels) {
                    out.extend_from_slice(&[c[0], c[1], c[2]]);
                }
            }
            SampleLayout::BGRX8 => {
                let row_pixels = canvas_width as usize;
                for c in src.as_chunks::<4>().0.iter().take(row_pixels) {
                    out.extend_from_slice(&[c[2], c[1], c[0]]);
                }
            }
            _ => {
                return Err(at!(PngError::from(
                    zencodec::UnsupportedOperation::PixelFormat
                )));
            }
        }
    }
    Ok(())
}

impl TrueStreamingState {
    /// Initialize true streaming state: write PNG signature, IHDR, and metadata,
    /// then start the IDAT chunk with a zlib header. With `streams_output`
    /// (after `begin`) bytes are handed out as they are written, so only the
    /// header is reserved; otherwise the whole file is, as `finish` returns it.
    #[allow(clippy::too_many_arguments)]
    fn new(
        width: u32,
        height: u32,
        color_type: crate::encode::ColorType,
        bit_depth: crate::encode::BitDepth,
        row_bytes: usize,
        metadata: Option<&Metadata>,
        policy: Option<&zencodec::encode::EncodePolicy>,
        config: &EncodeConfig,
        streams_output: bool,
    ) -> Result<Self, At<PngError>> {
        use crate::chunk::{PNG_SIGNATURE, write::write_chunk};
        use crate::encoder::{metadata_size_estimate, write_all_metadata};

        let filtered_row = row_bytes + 1; // filter byte + row data
        let total_filtered = filtered_row * height as usize;
        let num_blocks = if total_filtered == 0 {
            1
        } else {
            total_filtered.div_ceil(65535)
        };
        let idat_data_len = 2 + 5 * num_blocks + total_filtered + 4; // zlib header + blocks + adler

        // PNG chunk lengths are u32. Reject images whose stored IDAT exceeds this.
        if idat_data_len > u32::MAX as usize {
            return Err(at!(PngError::LimitExceeded(
                zencodec::LimitExceeded::OutputSize {
                    actual: idat_data_len as u64,
                    max: u32::MAX as u64,
                }
            )));
        }

        // Build metadata
        let effective_meta =
            apply_encode_policy(metadata, policy, Some(color_type.channels()), config.cicp)?;
        let write_meta = crate::encode::png_write_meta(effective_meta.as_ref(), config)?;

        // Signature, IHDR, metadata, IDAT length and type, zlib header.
        let header = 8 + 25 + metadata_size_estimate(&write_meta) + 8 + 2;
        let est = if streams_output {
            header
        } else {
            8 + 25 + (12 + idat_data_len) + 12 + metadata_size_estimate(&write_meta)
        };
        let mut output = Vec::with_capacity(est);

        // PNG signature
        output.extend_from_slice(&PNG_SIGNATURE);

        // IHDR
        let mut ihdr = [0u8; 13];
        ihdr[0..4].copy_from_slice(&width.to_be_bytes());
        ihdr[4..8].copy_from_slice(&height.to_be_bytes());
        ihdr[8] = match bit_depth {
            crate::encode::BitDepth::Eight => 8,
            crate::encode::BitDepth::Sixteen => 16,
        };
        ihdr[9] = match color_type {
            crate::encode::ColorType::Grayscale => 0,
            crate::encode::ColorType::Rgb => 2,
            crate::encode::ColorType::GrayscaleAlpha => 4,
            crate::encode::ColorType::Rgba => 6,
        };
        write_chunk(&mut output, b"IHDR", &ihdr);

        // Metadata chunks
        write_all_metadata(&mut output, &write_meta)?;

        // Start IDAT chunk: length (placeholder) + "IDAT"
        let idat_len_pos = output.len();
        output.extend_from_slice(&(idat_data_len as u32).to_be_bytes());
        output.extend_from_slice(b"IDAT");

        // Zlib header (no compression)
        output.extend_from_slice(&[0x78, 0x01]);

        Ok(Self {
            output,
            convert_buf: vec![0u8; row_bytes],
            row_bytes,
            rows_pushed: 0,
            adler: 1,
            idat_len_pos,
            block_remaining: 0,
            filtered_remaining: total_filtered,
            tail: crate::encoder::tail_ancillary_bytes(&write_meta),
            crc: None,
        })
    }

    /// Hand bytes out as they are written: the IDAT CRC is kept running
    /// instead of computed over the buffer at `finish`.
    fn stream_output(&mut self) {
        let start = self.idat_len_pos + 4;
        self.crc = Some((zenflate::crc32(0, &self.output[start..]), self.output.len()));
    }

    /// Fold the bytes written since the last call into the running CRC.
    fn sync_crc(&mut self) {
        if let Some((crc, from)) = self.crc {
            self.crc = Some((
                zenflate::crc32(crc, &self.output[from..]),
                self.output.len(),
            ));
        }
    }

    /// Take every output byte (handed out), leaving a buffer of the same
    /// capacity: [`drop_front`](Self::drop_front) of everything, without
    /// the copy.
    fn take_all(&mut self) -> Vec<u8> {
        self.sync_crc();
        let n = self.output.len();
        let taken = core::mem::replace(&mut self.output, Vec::with_capacity(n));
        if let Some((crc, from)) = self.crc {
            self.crc = Some((crc, from - n));
        }
        taken
    }

    /// Drop the first `n` output bytes (handed out).
    fn drop_front(&mut self, n: usize) {
        self.sync_crc();
        self.output.drain(..n);
        if let Some((crc, from)) = self.crc {
            self.crc = Some((crc, from - n));
        }
    }

    /// Push one row from `self.convert_buf` (already written by caller).
    /// Avoids passing a borrow of self's own field to push_raw_row.
    fn push_converted_row(&mut self) {
        // Write filter byte (0x00 = None).
        if self.block_remaining == 0 {
            let block_len = self.filtered_remaining.min(65535);
            let is_final = block_len >= self.filtered_remaining;
            write_stored_block_header(&mut self.output, block_len, is_final);
            self.block_remaining = block_len;
        }
        self.output.push(0u8);
        self.block_remaining -= 1;
        self.filtered_remaining -= 1;

        // Write row data from convert_buf, splitting across blocks.
        let mut pos = 0;
        let row_bytes = self.row_bytes;
        while pos < row_bytes {
            if self.block_remaining == 0 {
                let block_len = self.filtered_remaining.min(65535);
                let is_final = block_len >= self.filtered_remaining;
                write_stored_block_header(&mut self.output, block_len, is_final);
                self.block_remaining = block_len;
            }
            let n = (row_bytes - pos).min(self.block_remaining);
            self.output
                .extend_from_slice(&self.convert_buf[pos..pos + n]);
            pos += n;
            self.block_remaining -= n;
            self.filtered_remaining -= n;
        }

        // Adler-32: filter byte (0x00) then row data.
        let s1 = self.adler & 0xFFFF;
        let s2 = ((self.adler >> 16) + s1) % 65521;
        self.adler = (s2 << 16) | s1;
        self.adler = zenflate::adler32(self.adler, &self.convert_buf[..row_bytes]);

        self.rows_pushed += 1;
    }

    /// Push one row of converted pixel data (already in PNG byte order).
    /// Writes filter byte + row data as stored DEFLATE blocks.
    fn push_raw_row(&mut self, row: &[u8]) {
        debug_assert_eq!(row.len(), self.row_bytes);

        // Write filter byte (0x00 = None) — effort 0 always uses None filter.
        if self.block_remaining == 0 {
            let block_len = self.filtered_remaining.min(65535);
            let is_final = block_len >= self.filtered_remaining;
            write_stored_block_header(&mut self.output, block_len, is_final);
            self.block_remaining = block_len;
        }
        self.output.push(0u8);
        self.block_remaining -= 1;
        self.filtered_remaining -= 1;

        // Write row data, splitting across stored blocks as needed.
        let mut data = row;
        while !data.is_empty() {
            if self.block_remaining == 0 {
                let block_len = self.filtered_remaining.min(65535);
                let is_final = block_len >= self.filtered_remaining;
                write_stored_block_header(&mut self.output, block_len, is_final);
                self.block_remaining = block_len;
            }
            let n = data.len().min(self.block_remaining);
            self.output.extend_from_slice(&data[..n]);
            data = &data[n..];
            self.block_remaining -= n;
            self.filtered_remaining -= n;
        }

        // Update Adler-32: filter byte (0x00) then row data.
        // Manual update for the 0x00 filter byte: s2 += s1 (since byte is 0).
        let s1 = self.adler & 0xFFFF;
        let s2 = ((self.adler >> 16) + s1) % 65521;
        self.adler = (s2 << 16) | s1;
        self.adler = zenflate::adler32(self.adler, row);

        self.rows_pushed += 1;
    }

    /// Finalize the PNG: write Adler-32, backpatch IDAT length, CRC, IEND.
    fn finish(mut self) -> Vec<u8> {
        // Write Adler-32 checksum
        self.output.extend_from_slice(&self.adler.to_be_bytes());

        // CRC-32 over "IDAT" + data (starts 4 bytes after idat_len_pos),
        // kept running when the bytes before it were handed out already.
        self.sync_crc();
        let crc = match self.crc {
            Some((crc, _)) => crc,
            None => zenflate::crc32(0, &self.output[self.idat_len_pos + 4..]),
        };
        self.output.extend_from_slice(&crc.to_be_bytes());

        // IEND
        self.output.extend_from_slice(&self.tail);
        crate::chunk::write::write_chunk(&mut self.output, b"IEND", &[]);

        self.output
    }
}

impl PreFilteredState {
    /// Initialize pre-filtered streaming: build PNG preamble, allocate filter buffers.
    #[allow(clippy::too_many_arguments)]
    fn new(
        width: u32,
        height: u32,
        color_type: crate::encode::ColorType,
        bit_depth: crate::encode::BitDepth,
        row_bytes: usize,
        bpp: usize,
        metadata: Option<&Metadata>,
        policy: Option<&zencodec::encode::EncodePolicy>,
        config: &EncodeConfig,
    ) -> Result<Self, At<PngError>> {
        use crate::chunk::{PNG_SIGNATURE, write::write_chunk};
        use crate::encoder::{metadata_size_estimate, write_all_metadata};

        let effective_meta =
            apply_encode_policy(metadata, policy, Some(color_type.channels()), config.cicp)?;
        let write_meta = crate::encode::png_write_meta(effective_meta.as_ref(), config)?;

        // Build preamble: PNG signature + IHDR + metadata
        let est = 8 + 25 + metadata_size_estimate(&write_meta);
        let mut preamble = Vec::with_capacity(est);
        preamble.extend_from_slice(&PNG_SIGNATURE);

        let mut ihdr = [0u8; 13];
        ihdr[0..4].copy_from_slice(&width.to_be_bytes());
        ihdr[4..8].copy_from_slice(&height.to_be_bytes());
        ihdr[8] = match bit_depth {
            crate::encode::BitDepth::Eight => 8,
            crate::encode::BitDepth::Sixteen => 16,
        };
        ihdr[9] = match color_type {
            crate::encode::ColorType::Grayscale => 0,
            crate::encode::ColorType::Rgb => 2,
            crate::encode::ColorType::GrayscaleAlpha => 4,
            crate::encode::ColorType::Rgba => 6,
        };
        write_chunk(&mut preamble, b"IHDR", &ihdr);
        write_all_metadata(&mut preamble, &write_meta)?;

        let filtered_row = row_bytes + 1;
        let total_filtered = filtered_row * height as usize;

        Ok(Self {
            preamble,
            filtered_data: Vec::with_capacity(total_filtered),
            prev_row: vec![0u8; row_bytes],
            convert_buf: vec![0u8; row_bytes],
            filter_type: 4, // Paeth
            bpp,
            row_bytes,
            rows_pushed: 0,
            tail: crate::encoder::tail_ancillary_bytes(&write_meta),
            color_type,
            bit_depth,
            level: crate::encoder::compress::effort1_level(),
        })
    }

    /// Push one row of pixel data (already in PNG byte order). Applies Paeth filter.
    fn push_raw_row(&mut self, row: &[u8]) {
        debug_assert_eq!(row.len(), self.row_bytes);

        // Filter byte
        self.filtered_data.push(self.filter_type);

        // Apply Paeth filter
        let start = self.filtered_data.len();
        self.filtered_data.resize(start + self.row_bytes, 0);
        crate::encoder::filter::apply_filter(
            self.filter_type,
            row,
            &self.prev_row,
            self.bpp,
            &mut self.filtered_data[start..],
        );

        // Save current row as prev
        self.prev_row.copy_from_slice(row);
        self.rows_pushed += 1;
    }

    /// Push one row from `self.convert_buf`. Avoids borrow issues.
    fn push_converted_row(&mut self) {
        // Filter byte
        self.filtered_data.push(self.filter_type);

        // Apply Paeth filter from convert_buf
        let start = self.filtered_data.len();
        let row_bytes = self.row_bytes;
        self.filtered_data.resize(start + row_bytes, 0);
        crate::encoder::filter::apply_filter(
            self.filter_type,
            &self.convert_buf[..row_bytes],
            &self.prev_row,
            self.bpp,
            &mut self.filtered_data[start..],
        );

        // Save current row as prev
        self.prev_row
            .copy_from_slice(&self.convert_buf[..row_bytes]);
        self.rows_pushed += 1;
    }

    /// Compress pre-filtered data and assemble the final PNG.
    ///
    /// Peak memory during this call: ~2× image (filtered_data + compress_bound).
    /// After compression, filtered_data is dropped before assembling output.
    fn finish(self, pulse: &dyn how_far::Pulse) -> Result<Vec<u8>, At<PngError>> {
        use crate::chunk::write::write_chunk;

        // Destructure to allow dropping filtered_data independently.
        let Self {
            preamble,
            filtered_data,
            level,
            tail,
            rows_pushed,
            ..
        } = self;

        pulse.check().map_err(|e| at!(PngError::from(e)))?;

        // Compress filtered data with zenflate.
        // Peak: filtered_data (~1×) + compressed_bound (~1×) = ~2× image.
        let mut compressor = zenflate::Compressor::new(level);
        let bound = zenflate::Compressor::zlib_compress_bound(filtered_data.len());
        let mut compressed = vec![0u8; bound];
        let len = compressor
            .zlib_compress(&filtered_data, &mut compressed, pulse)
            .map_err(|e| match e {
                zenflate::CompressionError::Stopped(reason) => PngError::Stopped(reason),
                // `bound` came from zenflate's own `zlib_compress_bound`, so a
                // non-Stopped failure here (currently only `InsufficientSpace`)
                // is an unclassified zenflate-side contract violation, not
                // something zenpng's own logic got wrong.
                other => PngError::Internal(
                    zencodec::errors::InternalKind::Dependency,
                    alloc::format!("compression failed: {other}"),
                ),
            })?;
        compressed.truncate(len);

        // Free the filtered data before building output.
        drop(filtered_data);

        // Assemble: preamble + IDAT + tail ancillary chunks + IEND
        let mut out = preamble;
        out.reserve(12 + compressed.len() + tail.len() + 12);
        write_chunk(&mut out, b"IDAT", &compressed);
        out.extend_from_slice(&tail);
        write_chunk(&mut out, b"IEND", &[]);

        how_far::ProgressExt::step(pulse, u64::from(rows_pushed).max(1))
            .map_err(|e| at!(PngError::from(e)))?;

        Ok(out)
    }
}

/// Write a stored DEFLATE block header (5 bytes).
fn write_stored_block_header(out: &mut Vec<u8>, len: usize, is_final: bool) {
    out.push(if is_final { 1 } else { 0 });
    out.push((len & 0xFF) as u8);
    out.push(((len >> 8) & 0xFF) as u8);
    let nlen = !len & 0xFFFF;
    out.push((nlen & 0xFF) as u8);
    out.push(((nlen >> 8) & 0xFF) as u8);
}

/// Copy rows from a typed ImgVec into a PixelViewMut via byte reinterpretation.
fn copy_rows_u8<P: Copy>(src: &imgref::ImgVec<P>, dst: &mut PixelViewMut<'_>)
where
    [P]: rgb::ComponentBytes<u8>,
{
    use rgb::ComponentBytes;
    for y in 0..src.height().min(dst.height() as usize) {
        let src_row = &src.buf()[y * src.stride()..][..src.width()];
        let src_bytes = src_row.as_bytes();
        let dst_row = dst.row_mut(y as u32);
        let n = src_bytes.len().min(dst_row.len());
        dst_row[..n].copy_from_slice(&src_bytes[..n]);
    }
}

/// Decode into linear RGB f32.
fn decode_into_rgb_f32(pixels: PixelBuf, dst: &mut PixelViewMut<'_>) {
    use linear_srgb::default::srgb_u8_to_linear;

    let src = to_rgb8(pixels);
    for y in 0..src.height().min(dst.height() as usize) {
        let src_row = &src.buf()[y * src.stride()..][..src.width()];
        let dst_row = dst.row_mut(y as u32);
        for (i, s) in src_row.iter().enumerate() {
            let offset = i * 12;
            if offset + 12 > dst_row.len() {
                break;
            }
            let r = srgb_u8_to_linear(s.r);
            let g = srgb_u8_to_linear(s.g);
            let b = srgb_u8_to_linear(s.b);
            dst_row[offset..offset + 4].copy_from_slice(&r.to_ne_bytes());
            dst_row[offset + 4..offset + 8].copy_from_slice(&g.to_ne_bytes());
            dst_row[offset + 8..offset + 12].copy_from_slice(&b.to_ne_bytes());
        }
    }
}

/// Decode into linear RGBA f32.
fn decode_into_rgba_f32(pixels: PixelBuf, dst: &mut PixelViewMut<'_>) {
    use linear_srgb::default::srgb_u8_to_linear;

    let src = to_rgba8(pixels);
    for y in 0..src.height().min(dst.height() as usize) {
        let src_row = &src.buf()[y * src.stride()..][..src.width()];
        let dst_row = dst.row_mut(y as u32);
        for (i, s) in src_row.iter().enumerate() {
            let offset = i * 16;
            if offset + 16 > dst_row.len() {
                break;
            }
            let r = srgb_u8_to_linear(s.r);
            let g = srgb_u8_to_linear(s.g);
            let b = srgb_u8_to_linear(s.b);
            dst_row[offset..offset + 4].copy_from_slice(&r.to_ne_bytes());
            dst_row[offset + 4..offset + 8].copy_from_slice(&g.to_ne_bytes());
            dst_row[offset + 8..offset + 12].copy_from_slice(&b.to_ne_bytes());
            dst_row[offset + 12..offset + 16].copy_from_slice(&(s.a as f32 / 255.0).to_ne_bytes());
        }
    }
}

/// Decode into linear Gray f32.
fn decode_into_gray_f32(pixels: PixelBuf, dst: &mut PixelViewMut<'_>) {
    use linear_srgb::default::srgb_u8_to_linear;

    let src = to_gray8(pixels);
    for y in 0..src.height().min(dst.height() as usize) {
        let src_row = &src.buf()[y * src.stride()..][..src.width()];
        let dst_row = dst.row_mut(y as u32);
        for (i, s) in src_row.iter().enumerate() {
            let offset = i * 4;
            if offset + 4 > dst_row.len() {
                break;
            }
            let v = srgb_u8_to_linear(s.value());
            dst_row[offset..offset + 4].copy_from_slice(&v.to_ne_bytes());
        }
    }
}

// ── U16 conversion helpers ───────────────────────────────────────────

/// Byte-swap native-endian u16 samples to big-endian for PNG.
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

/// Convert any PixelBuf to Rgb<u16>. Upscales 8-bit by v*257.
fn to_rgb16(pixels: PixelBuf) -> imgref::ImgVec<Rgb<u16>> {
    let desc = pixels.format();
    let w = pixels.width() as usize;
    let h = pixels.height() as usize;
    match (desc.layout().sample(), desc.layout().order()) {
        (SampleType::U16, ChannelOrder::Rgb) => {
            let img = pixels.as_view().as_imgref::<Rgb<u16>>().unwrap();
            let buf: Vec<Rgb<u16>> = img.pixels().collect();
            imgref::ImgVec::new(buf, w, h)
        }
        (SampleType::U16, ChannelOrder::Rgba) => {
            let img = pixels.as_view().as_imgref::<Rgba<u16>>().unwrap();
            let buf: Vec<Rgb<u16>> = img
                .pixels()
                .map(|p| Rgb {
                    r: p.r,
                    g: p.g,
                    b: p.b,
                })
                .collect();
            imgref::ImgVec::new(buf, w, h)
        }
        (SampleType::U16, ChannelOrder::Gray) => {
            let img = pixels.as_view().as_imgref::<Gray<u16>>().unwrap();
            let buf: Vec<Rgb<u16>> = img
                .pixels()
                .map(|p| {
                    let v = p.value();
                    Rgb { r: v, g: v, b: v }
                })
                .collect();
            imgref::ImgVec::new(buf, w, h)
        }
        (SampleType::U16, ChannelOrder::GrayAlpha) => {
            let img = pixels.as_view().as_imgref::<GrayAlpha16>().unwrap();
            let buf: Vec<Rgb<u16>> = img
                .pixels()
                .map(|p| {
                    let v = p.v;
                    Rgb { r: v, g: v, b: v }
                })
                .collect();
            imgref::ImgVec::new(buf, w, h)
        }
        _ => {
            // Upscale 8-bit via to_rgb8
            let rgb8 = to_rgb8(pixels);
            let buf: Vec<Rgb<u16>> = rgb8
                .into_buf()
                .into_iter()
                .map(|p| Rgb {
                    r: p.r as u16 * 257,
                    g: p.g as u16 * 257,
                    b: p.b as u16 * 257,
                })
                .collect();
            imgref::ImgVec::new(buf, w, h)
        }
    }
}

/// Convert any PixelBuf to Rgba<u16>. Upscales 8-bit by v*257.
fn to_rgba16(pixels: PixelBuf) -> imgref::ImgVec<Rgba<u16>> {
    let desc = pixels.format();
    let w = pixels.width() as usize;
    let h = pixels.height() as usize;
    match (desc.layout().sample(), desc.layout().order()) {
        (SampleType::U16, ChannelOrder::Rgba) => {
            let img = pixels.as_view().as_imgref::<Rgba<u16>>().unwrap();
            let buf: Vec<Rgba<u16>> = img.pixels().collect();
            imgref::ImgVec::new(buf, w, h)
        }
        (SampleType::U16, ChannelOrder::Rgb) => {
            let img = pixels.as_view().as_imgref::<Rgb<u16>>().unwrap();
            let buf: Vec<Rgba<u16>> = img
                .pixels()
                .map(|p| Rgba {
                    r: p.r,
                    g: p.g,
                    b: p.b,
                    a: 65535,
                })
                .collect();
            imgref::ImgVec::new(buf, w, h)
        }
        (SampleType::U16, ChannelOrder::Gray) => {
            let img = pixels.as_view().as_imgref::<Gray<u16>>().unwrap();
            let buf: Vec<Rgba<u16>> = img
                .pixels()
                .map(|p| {
                    let v = p.value();
                    Rgba {
                        r: v,
                        g: v,
                        b: v,
                        a: 65535,
                    }
                })
                .collect();
            imgref::ImgVec::new(buf, w, h)
        }
        (SampleType::U16, ChannelOrder::GrayAlpha) => {
            let img = pixels.as_view().as_imgref::<GrayAlpha16>().unwrap();
            let buf: Vec<Rgba<u16>> = img
                .pixels()
                .map(|p| Rgba {
                    r: p.v,
                    g: p.v,
                    b: p.v,
                    a: p.a,
                })
                .collect();
            imgref::ImgVec::new(buf, w, h)
        }
        _ => {
            // Upscale 8-bit via to_rgba8
            let rgba8 = to_rgba8(pixels);
            let buf: Vec<Rgba<u16>> = rgba8
                .into_buf()
                .into_iter()
                .map(|p| Rgba {
                    r: p.r as u16 * 257,
                    g: p.g as u16 * 257,
                    b: p.b as u16 * 257,
                    a: p.a as u16 * 257,
                })
                .collect();
            imgref::ImgVec::new(buf, w, h)
        }
    }
}

/// Convert any PixelBuf to Gray<u16>. Upscales 8-bit by v*257.
fn to_gray16(pixels: PixelBuf) -> imgref::ImgVec<Gray<u16>> {
    let desc = pixels.format();
    let w = pixels.width() as usize;
    let h = pixels.height() as usize;
    match (desc.layout().sample(), desc.layout().order()) {
        (SampleType::U16, ChannelOrder::Gray) => {
            let img = pixels.as_view().as_imgref::<Gray<u16>>().unwrap();
            let buf: Vec<Gray<u16>> = img.pixels().collect();
            imgref::ImgVec::new(buf, w, h)
        }
        (SampleType::U16, ChannelOrder::GrayAlpha) => {
            let img = pixels.as_view().as_imgref::<GrayAlpha16>().unwrap();
            let buf: Vec<Gray<u16>> = img.pixels().map(|p| Gray(p.v)).collect();
            imgref::ImgVec::new(buf, w, h)
        }
        (SampleType::U16, ChannelOrder::Rgb) => {
            let img = pixels.as_view().as_imgref::<Rgb<u16>>().unwrap();
            let buf: Vec<Gray<u16>> = img
                .pixels()
                .map(|p| {
                    let luma =
                        ((p.r as u32 * 77 + p.g as u32 * 150 + p.b as u32 * 29 + 128) >> 8) as u16;
                    Gray(luma)
                })
                .collect();
            imgref::ImgVec::new(buf, w, h)
        }
        (SampleType::U16, ChannelOrder::Rgba) => {
            let img = pixels.as_view().as_imgref::<Rgba<u16>>().unwrap();
            let buf: Vec<Gray<u16>> = img
                .pixels()
                .map(|p| {
                    let luma =
                        ((p.r as u32 * 77 + p.g as u32 * 150 + p.b as u32 * 29 + 128) >> 8) as u16;
                    Gray(luma)
                })
                .collect();
            imgref::ImgVec::new(buf, w, h)
        }
        _ => {
            // Upscale 8-bit via to_gray8
            let gray8 = to_gray8(pixels);
            let buf: Vec<Gray<u16>> = gray8
                .into_buf()
                .into_iter()
                .map(|p| Gray(p.value() as u16 * 257))
                .collect();
            imgref::ImgVec::new(buf, w, h)
        }
    }
}

/// Decode into Rgb<u16> target buffer.
fn decode_into_rgb16(pixels: PixelBuf, dst: &mut PixelViewMut<'_>) {
    let src = to_rgb16(pixels);
    for y in 0..src.height().min(dst.height() as usize) {
        let src_row = &src.buf()[y * src.stride()..][..src.width()];
        let dst_row = dst.row_mut(y as u32);
        for (i, s) in src_row.iter().enumerate() {
            let offset = i * 6;
            if offset + 6 > dst_row.len() {
                break;
            }
            dst_row[offset..offset + 2].copy_from_slice(&s.r.to_ne_bytes());
            dst_row[offset + 2..offset + 4].copy_from_slice(&s.g.to_ne_bytes());
            dst_row[offset + 4..offset + 6].copy_from_slice(&s.b.to_ne_bytes());
        }
    }
}

/// Decode into Rgba<u16> target buffer.
fn decode_into_rgba16(pixels: PixelBuf, dst: &mut PixelViewMut<'_>) {
    let src = to_rgba16(pixels);
    for y in 0..src.height().min(dst.height() as usize) {
        let src_row = &src.buf()[y * src.stride()..][..src.width()];
        let dst_row = dst.row_mut(y as u32);
        for (i, s) in src_row.iter().enumerate() {
            let offset = i * 8;
            if offset + 8 > dst_row.len() {
                break;
            }
            dst_row[offset..offset + 2].copy_from_slice(&s.r.to_ne_bytes());
            dst_row[offset + 2..offset + 4].copy_from_slice(&s.g.to_ne_bytes());
            dst_row[offset + 4..offset + 6].copy_from_slice(&s.b.to_ne_bytes());
            dst_row[offset + 6..offset + 8].copy_from_slice(&s.a.to_ne_bytes());
        }
    }
}

/// Decode into Gray<u16> target buffer.
fn decode_into_gray16(pixels: PixelBuf, dst: &mut PixelViewMut<'_>) {
    let src = to_gray16(pixels);
    for y in 0..src.height().min(dst.height() as usize) {
        let src_row = &src.buf()[y * src.stride()..][..src.width()];
        let dst_row = dst.row_mut(y as u32);
        for (i, s) in src_row.iter().enumerate() {
            let offset = i * 2;
            if offset + 2 > dst_row.len() {
                break;
            }
            dst_row[offset..offset + 2].copy_from_slice(&s.value().to_ne_bytes());
        }
    }
}

// ── decode_rows helpers ──────────────────────────────────────────────

/// Get the PixelFormat for decoded PixelBuf.
fn pixel_descriptor_for_data(pixels: &PixelBuf) -> PixelFormat {
    pixels.format().clone()
}

/// Get raw pixel bytes from PixelBuf (copies to contiguous bytes).
fn pixel_data_bytes(pixels: &PixelBuf) -> Vec<u8> {
    pixels
        .as_view()
        .to_contiguous_bytes()
        .expect("native PNG buffer")
        .into_owned()
}

// ── Tests ────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use imgref::Img;
    use rgb::{Gray, Rgb, Rgba};
    use zencodec::decode::{Decode, DecodeJob, DecoderConfig};
    use zencodec::encode::{EncodeJob, EncoderConfig};

    /// Pattern B forcing test: drive the zenpng decoder through the **dyn**
    /// surface so its `At<CodecError>` is erased to `Box<dyn Error>` (the
    /// `BoxedError` left after dyn dispatch), and assert a generic consumer
    /// still recovers the [`ErrorCategory`](zencodec::ErrorCategory) *and* the
    /// originating codec name. Under the old Pattern A (`type Error =
    /// At<PngError>`) both would be `None` after erasure — there is no shared
    /// concrete type to downcast to. This is the regression gate for the
    /// envelope.
    #[test]
    fn envelope_category_survives_dyn_erasure() {
        use zencodec::decode::DynDecoderConfig;
        use zencodec::errors::{ImageError, UnsupportedImageKind};
        use zencodec::{CodecError, CodecErrorExt, ErrorCategory};

        let cfg = PngDecoderConfig::new();
        let dyn_cfg: &dyn DynDecoderConfig = &cfg;
        let erased = dyn_cfg
            .dyn_job()
            .probe(b"not a PNG")
            .expect_err("malformed input must fail to probe");

        // `probe_png` rejects the bad signature with `PngError::NotPng`, which
        // the `CategorizedError` impl maps to `Image(Unsupported(Type))` (this
        // data isn't a PNG at all, as opposed to a recognized-but-corrupt PNG);
        // the envelope carries both that category and the codec name through
        // erasure.
        assert_eq!(
            erased.error_category(),
            Some(ErrorCategory::Image(ImageError::Unsupported(
                UnsupportedImageKind::Type
            )))
        );
        assert_eq!(
            erased.codec_error().and_then(CodecError::codec),
            Some("zenpng")
        );
    }

    #[test]
    fn encoding_rgb8() {
        let enc = PngEncoderConfig::new();
        let pixels: Vec<Rgb<u8>> = vec![
            Rgb {
                r: 128,
                g: 64,
                b: 32
            };
            64
        ];
        let img = Img::new(pixels, 8, 8);
        let output = enc
            .encode_rgb8(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB)
                    .unwrap(),
            )
            .unwrap();
        assert!(!output.data().is_empty());
        assert_eq!(output.format(), ImageFormat::Png);
        assert_eq!(
            &output.data()[0..8],
            &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]
        );
    }

    #[test]
    fn encoding_rgba8() {
        let enc = PngEncoderConfig::new();
        let pixels: Vec<Rgba<u8>> = vec![
            Rgba {
                r: 100,
                g: 150,
                b: 200,
                a: 128,
            };
            64
        ];
        let img = Img::new(pixels, 8, 8);
        let output = enc
            .encode_rgba8(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                    .unwrap(),
            )
            .unwrap();
        assert!(!output.data().is_empty());
    }

    #[test]
    fn encoding_gray8() {
        let enc = PngEncoderConfig::new();
        let pixels = vec![Gray::new(128u8); 64];
        let img = Img::new(pixels, 8, 8);
        let output = enc
            .encode_gray8(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::GRAY_SRGB)
                    .unwrap(),
            )
            .unwrap();
        assert!(!output.data().is_empty());
    }

    #[test]
    fn decode_roundtrip() {
        let enc = PngEncoderConfig::new();
        let pixels: Vec<Rgb<u8>> = vec![
            Rgb {
                r: 200,
                g: 100,
                b: 50
            };
            64
        ];
        let img = Img::new(pixels, 8, 8);
        let encoded = enc
            .encode_rgb8(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB)
                    .unwrap(),
            )
            .unwrap();

        let dec = PngDecoderConfig::new();
        let output = dec.decode(encoded.data()).unwrap();
        assert_eq!(output.info().width, 8);
        assert_eq!(output.info().height, 8);
        assert_eq!(output.info().format, ImageFormat::Png);
    }

    #[test]
    fn probe_header_info() {
        let enc = PngEncoderConfig::new();
        let pixels = vec![Rgb { r: 0u8, g: 0, b: 0 }; 100];
        let img = Img::new(pixels, 10, 10);
        let encoded = enc
            .encode_rgb8(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB)
                    .unwrap(),
            )
            .unwrap();

        let dec = PngDecoderConfig::new();
        let info = dec.probe_header(encoded.data()).unwrap();
        assert_eq!(info.width, 10);
        assert_eq!(info.height, 10);
        assert_eq!(info.format, ImageFormat::Png);
    }

    #[test]
    fn decode_into_rgb8_roundtrip() {
        let enc = PngEncoderConfig::new();
        let pixels = vec![
            Rgb {
                r: 128u8,
                g: 64,
                b: 32
            };
            64
        ];
        let img = Img::new(pixels.clone(), 8, 8);
        let encoded = enc
            .encode_rgb8(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB)
                    .unwrap(),
            )
            .unwrap();

        let dec = PngDecoderConfig::new();
        let mut buf = vec![Rgb { r: 0u8, g: 0, b: 0 }; 64];
        let mut dst = imgref::ImgVec::new(buf.clone(), 8, 8);
        let info = dec
            .decode_into_rgb8(
                encoded.data(),
                zenpixels::PixelViewMut::from_imgref_mut(dst.as_mut(), zenpixels::ColorSpace::SRGB)
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(info.width, 8);
        assert_eq!(info.height, 8);
        buf = dst.into_buf();
        assert_eq!(buf[0], pixels[0]);
    }

    #[test]
    fn encode_bgra8_roundtrip() {
        let enc = PngEncoderConfig::new();
        let pixels = vec![
            rgb::alt::BGRA::<u8> {
                b: 0,
                g: 0,
                r: 255,
                a: 255,
            },
            rgb::alt::BGRA {
                b: 0,
                g: 255,
                r: 0,
                a: 200,
            },
            rgb::alt::BGRA {
                b: 255,
                g: 0,
                r: 0,
                a: 128,
            },
            rgb::alt::BGRA {
                b: 128,
                g: 128,
                r: 128,
                a: 255,
            },
        ];
        let img = Img::new(pixels, 2, 2);
        let output = enc
            .encode_bgra8(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                    .unwrap(),
            )
            .unwrap();

        let dec = PngDecoderConfig::new();
        let decoded = dec.decode(output.data()).unwrap();
        let rgba = to_rgba8(decoded.into_buffer());
        let buf = rgba.buf();
        assert_eq!(
            buf[0],
            Rgba {
                r: 255,
                g: 0,
                b: 0,
                a: 255
            }
        );
        assert_eq!(
            buf[1],
            Rgba {
                r: 0,
                g: 255,
                b: 0,
                a: 200
            }
        );
    }

    #[test]
    fn supported_descriptors_includes_rgbx_and_bgrx() {
        use zencodec::encode::EncoderConfig;
        let desc = PngEncoderConfig::supported_pixel_formats();
        assert!(
            desc.contains(&zenpixels::formats::RGBX8_SRGB),
            "RGBX8_SRGB must be in supported_pixel_formats"
        );
        assert!(
            desc.contains(&zenpixels::formats::BGRX8_SRGB),
            "BGRX8_SRGB must be in supported_pixel_formats"
        );
    }

    #[test]
    fn fidelity_targets_roundtrip() {
        use zencodec::encode::{EncoderConfig, Fidelity};

        // PNG is lossless by default.
        let ll = PngEncoderConfig::new().with_fidelity(Fidelity::Lossless);
        assert_eq!(ll.resolved_target_fidelity(), Some(Fidelity::Lossless));
        assert_eq!(ll.is_lossless(), Some(true));

        // Codec quality dial round-trips as itself (and switches to lossy).
        let cq = PngEncoderConfig::new().with_fidelity(Fidelity::codec_quality(70.0));
        assert_eq!(
            cq.resolved_target_fidelity(),
            Some(Fidelity::codec_quality(70.0))
        );
        assert_eq!(cq.is_lossless(), Some(false));

        // SSIM2 + butteraugli map onto the quality dial (no native loop) and are
        // reported as the codec_quality they resolved to.
        let s2 = PngEncoderConfig::new().with_fidelity(Fidelity::ssim2(85.0));
        assert_eq!(
            s2.resolved_target_fidelity(),
            Some(Fidelity::codec_quality(ssim2_to_quality(85.0)))
        );
        assert_eq!(s2.is_lossless(), Some(false));

        let bt = PngEncoderConfig::new().with_fidelity(Fidelity::butteraugli(1.5));
        assert_eq!(
            bt.resolved_target_fidelity(),
            Some(Fidelity::codec_quality(butteraugli_to_quality(1.5)))
        );
        assert_eq!(bt.is_lossless(), Some(false));
    }

    #[test]
    fn encode_rgbx8_roundtrip() {
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

        // 16×16 image, RGBX8 layout: 4 bytes per pixel, byte 3 is padding.
        let w: u32 = 16;
        let h: u32 = 16;
        let mut buf = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            // padding byte 3 deliberately non-0xFF to confirm it's ignored
            buf.extend_from_slice(&[255, 128, 0, 0x13]);
        }
        let stride = (w * 4) as usize;
        let slice = PixelView::new(&buf, w, h, stride, &zenpixels::formats::RGBX8_SRGB).unwrap();

        let output = PngEncoderConfig::new()
            .job()
            .encoder()
            .unwrap()
            .encode(slice)
            .unwrap();
        assert_eq!(output.format(), ImageFormat::Png);
        assert!(!output.data().is_empty());

        let decoded = PngDecoderConfig::new().decode(output.data()).unwrap();
        let rgba = to_rgba8(decoded.into_buffer());
        let px = rgba.buf();
        assert_eq!(
            px[0],
            Rgba {
                r: 255,
                g: 128,
                b: 0,
                a: 255,
            },
            "RGBX8 padding byte must not leak into decoded alpha"
        );
    }

    #[test]
    fn encode_bgrx8_roundtrip() {
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

        let w: u32 = 16;
        let h: u32 = 16;
        let mut buf = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            // BGR order: B=0, G=128, R=255; padding byte deliberately non-0xFF
            buf.extend_from_slice(&[0, 128, 255, 0x42]);
        }
        let stride = (w * 4) as usize;
        let slice = PixelView::new(&buf, w, h, stride, &zenpixels::formats::BGRX8_SRGB).unwrap();

        let output = PngEncoderConfig::new()
            .job()
            .encoder()
            .unwrap()
            .encode(slice)
            .unwrap();
        assert!(!output.data().is_empty());

        let decoded = PngDecoderConfig::new().decode(output.data()).unwrap();
        let rgba = to_rgba8(decoded.into_buffer());
        let px = rgba.buf();
        assert_eq!(
            px[0],
            Rgba {
                r: 255,
                g: 128,
                b: 0,
                a: 255,
            },
            "BGRX8 padding byte must not leak into decoded alpha"
        );
    }

    #[test]
    fn encode_rgbx8_matches_rgb8_size() {
        // RGBX8 should produce an RGB PNG, not an RGBA PNG — size should match
        // (or be very close to) the equivalent RGB8 encode, not the RGBA8 encode.
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

        let w: u32 = 16;
        let h: u32 = 16;

        let mut rgbx = Vec::with_capacity((w * h * 4) as usize);
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for i in 0..(w * h) {
            let r = (i & 0xff) as u8;
            let g = ((i >> 1) & 0xff) as u8;
            let b = ((i >> 2) & 0xff) as u8;
            rgbx.extend_from_slice(&[r, g, b, 0x55]);
            rgb.extend_from_slice(&[r, g, b]);
        }

        let rgbx_slice = PixelView::new(
            &rgbx,
            w,
            h,
            (w * 4) as usize,
            &zenpixels::formats::RGBX8_SRGB,
        )
        .unwrap();
        let rgb_slice =
            PixelView::new(&rgb, w, h, (w * 3) as usize, &zenpixels::formats::RGB8_SRGB).unwrap();

        let rgbx_out = PngEncoderConfig::new()
            .job()
            .encoder()
            .unwrap()
            .encode(rgbx_slice)
            .unwrap();
        let rgb_out = PngEncoderConfig::new()
            .job()
            .encoder()
            .unwrap()
            .encode(rgb_slice)
            .unwrap();

        // Same channel count → same output size (deterministic encoder settings).
        assert_eq!(
            rgbx_out.data().len(),
            rgb_out.data().len(),
            "RGBX8 should encode as 3-channel RGB, matching RGB8 output size"
        );
    }

    #[test]
    fn f32_conversion_all_simd_tiers() {
        use archmage::testing::{CompileTimePolicy, for_each_token_permutation};
        use linear_srgb::default::{linear_to_srgb_u8, srgb_u8_to_linear};

        let report = for_each_token_permutation(CompileTimePolicy::Warn, |_perm| {
            // Encode linear f32 → PNG (sRGB u8) → decode to linear f32
            let pixels = vec![
                Rgb {
                    r: 0.0f32,
                    g: 0.5,
                    b: 1.0,
                },
                Rgb {
                    r: 0.25,
                    g: 0.75,
                    b: 0.1,
                },
                Rgb {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                },
                Rgb {
                    r: 1.0,
                    g: 1.0,
                    b: 1.0,
                },
            ];
            let img = Img::new(pixels.clone(), 2, 2);
            let enc = PngEncoderConfig::new();
            let output = enc
                .encode_rgb_f32(
                    zenpixels::PixelView::from_imgref(
                        img.as_ref(),
                        zenpixels::ColorSpace::LINEAR_SRGB,
                    )
                    .unwrap(),
                )
                .unwrap();

            let dec = PngDecoderConfig::new();
            let mut buf = vec![
                Rgb {
                    r: 0.0f32,
                    g: 0.0,
                    b: 0.0
                };
                4
            ];
            let mut dst = imgref::ImgVec::new(buf.clone(), 2, 2);
            dec.decode_into_rgb_f32(
                output.data(),
                zenpixels::PixelViewMut::from_imgref_mut(
                    dst.as_mut(),
                    zenpixels::ColorSpace::LINEAR_SRGB,
                )
                .unwrap(),
            )
            .unwrap();
            buf = dst.into_buf();

            // Roundtrip tolerance: linear→sRGB u8→linear introduces quantization
            for (orig, decoded) in pixels.iter().zip(buf.iter()) {
                let expected_r = srgb_u8_to_linear(linear_to_srgb_u8(orig.r.clamp(0.0, 1.0)));
                let expected_g = srgb_u8_to_linear(linear_to_srgb_u8(orig.g.clamp(0.0, 1.0)));
                let expected_b = srgb_u8_to_linear(linear_to_srgb_u8(orig.b.clamp(0.0, 1.0)));
                assert!(
                    (decoded.r - expected_r).abs() < 1e-5,
                    "r mismatch: {} vs {}",
                    decoded.r,
                    expected_r
                );
                assert!(
                    (decoded.g - expected_g).abs() < 1e-5,
                    "g mismatch: {} vs {}",
                    decoded.g,
                    expected_g
                );
                assert!(
                    (decoded.b - expected_b).abs() < 1e-5,
                    "b mismatch: {} vs {}",
                    decoded.b,
                    expected_b
                );
            }
        });
        assert!(report.permutations_run >= 1);
    }

    /// A PQ / Display-P3 buffer must survive encode unconverted AND come back
    /// self-describing. Both halves matter: before HDR descriptors were
    /// advertised, a PQ buffer whose primaries happened to match an sRGB entry
    /// was passed through by the *permissive* encode negotiator and written
    /// with no colour chunk at all — pixels intact, file claiming sRGB — while
    /// a Display-P3 one failed outright trying to gamut-convert without a peak
    /// luminance.
    #[test]
    fn hdr_and_wide_gamut_descriptors_round_trip_with_cicp() {
        use zencodec::decode::{Decode, DecodeJob, DecoderConfig};
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

        for (desc, name) in [
            (PixelFormat::RGB16_BT2100_PQ, "BT.2100 PQ"),
            (RGB16_P3_PQ, "Display-P3 PQ"),
            (PixelFormat::RGB8_DISPLAY_P3, "Display-P3 sRGB 8-bit"),
            (RGBA16_BT2100_PQ, "BT.2100 PQ with alpha"),
            (RGBA16_BT2100_HLG, "BT.2100 HLG with alpha"),
            (RGBA16_P3_PQ, "Display-P3 PQ with alpha"),
            (RGBA16_P3_HLG, "Display-P3 HLG with alpha"),
        ] {
            assert!(
                ENCODE_DESCRIPTORS.contains(&desc),
                "{name} must be advertised for encode, or the negotiator will \
                 convert it or silently mislabel it"
            );

            let (w, h) = (4u32, 2u32);
            let bpp = desc.layout().bytes_per_pixel();
            // A non-flat ramp on purpose: a constant buffer survives a transfer
            // conversion and would hide the very bug under test.
            let bytes: Vec<u8> = (0..(w as usize * h as usize * bpp))
                .map(|i| (i * 7 % 251) as u8)
                .collect();
            let src = PixelView::new(&bytes, w, h, w as usize * bpp, &desc).unwrap();

            let png = PngEncoderConfig::new()
                .job()
                .encoder()
                .unwrap()
                .encode(src)
                .unwrap();

            assert!(
                png.data().windows(4).any(|c| c == b"cICP"),
                "{name}: no cICP chunk — the file cannot describe its own pixels"
            );

            let out = PngDecoderConfig::new()
                .job()
                .decoder(alloc::borrow::Cow::Borrowed(png.data()), &[])
                .unwrap()
                .decode()
                .unwrap();
            let got = out.into_buffer();
            assert_eq!(got.format().color(), desc.color(), "{name}: color changed");
            assert_eq!(
                got.as_strided().unwrap().0,
                &bytes[..],
                "{name}: pixels changed — the encoder converted them"
            );
        }
    }

    /// The converse: plain sRGB must stay untagged. A cICP chunk on every
    /// ordinary PNG would be a size regression and a behaviour change for
    /// every existing caller.
    #[test]
    fn srgb_stays_untagged() {
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

        let bytes = vec![9u8; 4 * 2 * 3];
        let src = PixelView::new(&bytes, 4, 2, 4 * 3, &zenpixels::formats::RGB8_SRGB).unwrap();
        let png = PngEncoderConfig::new()
            .job()
            .encoder()
            .unwrap()
            .encode(src)
            .unwrap();
        assert!(
            !png.data().windows(4).any(|c| c == b"cICP"),
            "sRGB/BT.709 must not gain a cICP chunk"
        );
    }

    #[test]
    fn f32_rgba_roundtrip() {
        use linear_srgb::default::{linear_to_srgb_u8, srgb_u8_to_linear};

        let pixels = vec![
            Rgba {
                r: 0.0f32,
                g: 0.5,
                b: 1.0,
                a: 1.0,
            },
            Rgba {
                r: 0.25,
                g: 0.75,
                b: 0.1,
                a: 0.5,
            },
            Rgba {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            },
            Rgba {
                r: 1.0,
                g: 1.0,
                b: 1.0,
                a: 1.0,
            },
        ];
        let img = Img::new(pixels.clone(), 2, 2);
        let enc = PngEncoderConfig::new();
        let output = enc
            .encode_rgba_f32(
                zenpixels::PixelView::from_imgref(
                    img.as_ref(),
                    zenpixels::ColorSpace::LINEAR_SRGB_ALPHA,
                )
                .unwrap(),
            )
            .unwrap();

        let dec = PngDecoderConfig::new();
        let mut dst = imgref::ImgVec::new(
            vec![
                Rgba {
                    r: 0.0f32,
                    g: 0.0,
                    b: 0.0,
                    a: 0.0
                };
                4
            ],
            2,
            2,
        );
        dec.decode_into_rgba_f32(
            output.data(),
            zenpixels::PixelViewMut::from_imgref_mut(
                dst.as_mut(),
                zenpixels::ColorSpace::LINEAR_SRGB_ALPHA,
            )
            .unwrap(),
        )
        .unwrap();

        for (orig, decoded) in pixels.iter().zip(dst.buf().iter()) {
            let expected_r = srgb_u8_to_linear(linear_to_srgb_u8(orig.r.clamp(0.0, 1.0)));
            let expected_g = srgb_u8_to_linear(linear_to_srgb_u8(orig.g.clamp(0.0, 1.0)));
            let expected_b = srgb_u8_to_linear(linear_to_srgb_u8(orig.b.clamp(0.0, 1.0)));
            let expected_a = (orig.a * 255.0).round() / 255.0;
            assert!((decoded.r - expected_r).abs() < 1e-5, "r mismatch");
            assert!((decoded.g - expected_g).abs() < 1e-5, "g mismatch");
            assert!((decoded.b - expected_b).abs() < 1e-5, "b mismatch");
            assert!(
                (decoded.a - expected_a).abs() < 1e-2,
                "a mismatch: {} vs {}",
                decoded.a,
                expected_a
            );
        }
    }

    #[test]
    fn f32_gray_roundtrip() {
        use linear_srgb::default::{linear_to_srgb_u8, srgb_u8_to_linear};
        use rgb::Gray;

        let pixels = vec![Gray(0.0f32), Gray(0.18), Gray(0.5), Gray(1.0)];
        let img = Img::new(pixels.clone(), 2, 2);
        let enc = PngEncoderConfig::new();
        let output = enc
            .encode_gray_f32(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::GRAY_LINEAR)
                    .unwrap(),
            )
            .unwrap();

        let dec = PngDecoderConfig::new();
        let mut dst = imgref::ImgVec::new(vec![Gray(0.0f32); 4], 2, 2);
        dec.decode_into_gray_f32(
            output.data(),
            zenpixels::PixelViewMut::from_imgref_mut(
                dst.as_mut(),
                zenpixels::ColorSpace::GRAY_LINEAR,
            )
            .unwrap(),
        )
        .unwrap();

        for (orig, decoded) in pixels.iter().zip(dst.buf().iter()) {
            let expected = srgb_u8_to_linear(linear_to_srgb_u8(orig.value().clamp(0.0, 1.0)));
            assert!(
                (decoded.value() - expected).abs() < 1e-5,
                "gray mismatch: {} vs {}",
                decoded.value(),
                expected
            );
        }
    }

    #[test]
    fn f32_known_srgb_values() {
        use linear_srgb::default::srgb_u8_to_linear;

        // Encode known sRGB u8 values, decode to linear f32, verify conversion
        let pixels = vec![
            Rgb { r: 0u8, g: 0, b: 0 },
            Rgb {
                r: 128,
                g: 128,
                b: 128,
            },
            Rgb {
                r: 255,
                g: 255,
                b: 255,
            },
            Rgb { r: 255, g: 0, b: 0 },
        ];
        let img = Img::new(pixels, 2, 2);
        let enc = PngEncoderConfig::new();
        let output = enc
            .encode_rgb8(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB)
                    .unwrap(),
            )
            .unwrap();

        let dec = PngDecoderConfig::new();
        let mut dst = imgref::ImgVec::new(
            vec![
                Rgb {
                    r: 0.0f32,
                    g: 0.0,
                    b: 0.0
                };
                4
            ],
            2,
            2,
        );
        dec.decode_into_rgb_f32(
            output.data(),
            zenpixels::PixelViewMut::from_imgref_mut(
                dst.as_mut(),
                zenpixels::ColorSpace::LINEAR_SRGB,
            )
            .unwrap(),
        )
        .unwrap();

        let buf = dst.buf();
        // Black → 0.0 linear
        assert!(buf[0].r.abs() < 1e-6);
        assert!(buf[0].g.abs() < 1e-6);
        assert!(buf[0].b.abs() < 1e-6);
        // sRGB 128 → known linear value
        let expected_128 = srgb_u8_to_linear(128);
        assert!((buf[1].r - expected_128).abs() < 1e-5);
        // White → 1.0 linear
        assert!((buf[2].r - 1.0).abs() < 1e-6);
        assert!((buf[2].g - 1.0).abs() < 1e-6);
        assert!((buf[2].b - 1.0).abs() < 1e-6);
        // Pure red
        assert!((buf[3].r - 1.0).abs() < 1e-6);
        assert!(buf[3].g.abs() < 1e-6);
        assert!(buf[3].b.abs() < 1e-6);
    }

    #[test]
    fn format_is_correct() {
        assert_eq!(
            <PngEncoderConfig as EncoderConfig>::format(),
            ImageFormat::Png
        );
        assert_eq!(
            <PngDecoderConfig as DecoderConfig>::formats(),
            &[ImageFormat::Png]
        );
    }

    #[test]
    fn effort_getter_setter() {
        // Default (no effort set) → lossless
        let enc = PngEncoderConfig::new();
        assert_eq!(enc.generic_effort(), None);
        assert_eq!(enc.is_lossless(), Some(true));

        // effort 0 → None (store, no compression)
        let enc = PngEncoderConfig::new().with_generic_effort(0);
        assert_eq!(enc.generic_effort(), Some(0));

        // effort 1 → Fastest
        let enc = PngEncoderConfig::new().with_generic_effort(1);
        assert_eq!(enc.generic_effort(), Some(1));

        // effort 5 → Thorough
        let enc = PngEncoderConfig::new().with_generic_effort(5);
        assert_eq!(enc.generic_effort(), Some(5));
        assert_eq!(enc.is_lossless(), Some(true));

        // effort 9 → Crush
        let enc = PngEncoderConfig::new().with_generic_effort(9);
        assert_eq!(enc.generic_effort(), Some(9));

        // effort 10 → Maniac
        let enc = PngEncoderConfig::new().with_generic_effort(10);
        assert_eq!(enc.generic_effort(), Some(10));

        // effort 11 → Brag
        let enc = PngEncoderConfig::new().with_generic_effort(11);
        assert_eq!(enc.generic_effort(), Some(11));

        // effort 12+ → Minutes
        let enc = PngEncoderConfig::new().with_generic_effort(12);
        assert_eq!(enc.generic_effort(), Some(12));
    }

    #[test]
    fn output_info_matches_decode() {
        let pixels = vec![Rgb { r: 1u8, g: 2, b: 3 }; 6];
        let img = Img::new(pixels, 3, 2);
        let enc = PngEncoderConfig::new();
        let output = enc
            .encode_rgb8(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB)
                    .unwrap(),
            )
            .unwrap();

        let dec = PngDecoderConfig::new();
        let info = dec.clone().job().output_info(output.data()).unwrap();
        assert_eq!(info.width, 3);
        assert_eq!(info.height, 2);

        let decoded = dec.decode(output.data()).unwrap();
        assert_eq!(decoded.width(), info.width);
        assert_eq!(decoded.height(), info.height);
    }

    #[test]
    fn four_layer_encode_flow() {
        let pixels = vec![
            Rgb::<u8> { r: 255, g: 0, b: 0 },
            Rgb { r: 0, g: 255, b: 0 },
            Rgb { r: 0, g: 0, b: 255 },
            Rgb {
                r: 128,
                g: 128,
                b: 128,
            },
        ];
        let img = imgref::ImgVec::new(pixels, 2, 2);
        let config = PngEncoderConfig::new();

        use zencodec::encode::Encoder;
        let slice = crate::pixel::view_from_imgref(img.as_ref()).unwrap();
        let output = config.job().encoder().unwrap().encode(slice).unwrap();
        assert_eq!(output.format(), ImageFormat::Png);
        assert!(!output.data().is_empty());
    }

    #[test]
    fn four_layer_decode_flow() {
        let pixels = vec![
            Rgb {
                r: 100u8,
                g: 200,
                b: 50
            };
            4
        ];
        let img = imgref::ImgVec::new(pixels, 2, 2);
        let enc = PngEncoderConfig::new();
        let encoded = enc
            .encode_rgb8(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB)
                    .unwrap(),
            )
            .unwrap();

        let config = PngDecoderConfig::new();
        let decoded = config
            .job()
            .decoder(Cow::Borrowed(encoded.data()), &[])
            .unwrap()
            .decode()
            .unwrap();
        assert_eq!(decoded.width(), 2);
        assert_eq!(decoded.height(), 2);
    }

    #[test]
    fn encoding_clone_send_sync() {
        fn assert_traits<T: Clone + Send + Sync>() {}
        assert_traits::<PngEncoderConfig>();
    }

    /// Decoding with `AllocPreference::Fallible` (the `try_reserve` path)
    /// must produce byte-identical pixels to the default infallible path.
    #[test]
    fn fallible_alloc_decode_matches_default() {
        use zencodec::ResourceLimits;
        use zencodec::resources::AllocPreference;

        let (w, h) = (64usize, 48usize);

        // Decode `encoded` under the given AllocPreference and return the raw
        // decoded bytes (format-agnostic).
        let decode_bytes = |encoded: &[u8], pref: Option<AllocPreference>| -> Vec<u8> {
            let job = PngDecoderConfig::new().job();
            let job = match pref {
                Some(p) => {
                    job.with_limits(ResourceLimits::none().with_prefer_fallible_allocations(p))
                }
                None => job,
            };
            let out = job
                .decoder(Cow::Borrowed(encoded), &[])
                .unwrap()
                .decode()
                .unwrap();
            assert_eq!(out.width(), w as u32);
            assert_eq!(out.height(), h as u32);
            out.into_buffer()
                .as_view()
                .to_contiguous_bytes()
                .unwrap()
                .into_owned()
        };

        // All three modes must agree, for the same encoded input.
        let assert_all_modes_agree = |encoded: &[u8]| {
            let default = decode_bytes(encoded, None); // CodecDefault
            let fallible = decode_bytes(encoded, Some(AllocPreference::Fallible));
            let infallible = decode_bytes(encoded, Some(AllocPreference::Infallible));
            assert_eq!(
                default, fallible,
                "Fallible decode must be byte-identical to the default decode"
            );
            assert_eq!(
                default, infallible,
                "Infallible decode must be byte-identical to the default decode"
            );
        };

        // (1) RGB8, no tRNS → the passthrough fast path (big `alloc_zeroed`
        //     buffer + per-row scratch).
        let rgb8: Vec<Rgb<u8>> = (0..w * h)
            .map(|i| Rgb {
                r: (i % 251) as u8,
                g: ((i * 7) % 253) as u8,
                b: ((i * 13) % 249) as u8,
            })
            .collect();
        let enc8 = PngEncoderConfig::new()
            .encode_rgb8(
                zenpixels::PixelView::from_imgref(
                    imgref::ImgVec::new(rgb8, w, h).as_ref(),
                    zenpixels::ColorSpace::SRGB,
                )
                .unwrap(),
            )
            .unwrap();
        assert_all_modes_agree(enc8.data());

        // (2) RGB16 → the general path (`vec_with_capacity` accumulator +
        //     per-row raw copy), distinct from the 8-bit passthrough.
        let rgb16: Vec<Rgb<u16>> = (0..w * h)
            .map(|i| Rgb {
                r: ((i * 257) % 65521) as u16,
                g: ((i * 1031) % 65519) as u16,
                b: ((i * 2053) % 65497) as u16,
            })
            .collect();
        let enc16 = PngEncoderConfig::new()
            .encode_rgb16(
                zenpixels::PixelView::from_imgref(
                    imgref::ImgVec::new(rgb16, w, h).as_ref(),
                    zenpixels::ColorSpace::SRGB,
                )
                .unwrap(),
            )
            .unwrap();
        assert_all_modes_agree(enc16.data());
    }

    // NOTE: an end-to-end "enormous IHDR under Fallible returns LimitExceeded"
    // test is intentionally omitted here. PNG IHDR dimensions are u32, so the
    // largest buffer a crafted header can demand is bounded
    // (65535×65535×8 ≈ 34 GB) — small enough that a box with swap may actually
    // satisfy the `try_reserve`, which would make the test flaky on this shared
    // workstation. The graceful-OOM behaviour is instead covered
    // deterministically at the helper level by
    // `alloc_util::tests::alloc_zeroed_fallible_oom_returns_err`
    // (requests `usize::MAX / 2`, which no allocator can satisfy).

    #[test]
    fn decoding_clone_send_sync() {
        fn assert_traits<T: Clone + Send + Sync>() {}
        assert_traits::<PngDecoderConfig>();
    }

    #[test]
    fn rgb16_roundtrip() {
        let pixels = vec![
            Rgb::<u16> {
                r: 0,
                g: 32768,
                b: 65535,
            },
            Rgb {
                r: 1000,
                g: 50000,
                b: 12345,
            },
            Rgb {
                r: 65535,
                g: 0,
                b: 0,
            },
            Rgb {
                r: 0,
                g: 65535,
                b: 0,
            },
        ];
        let img = imgref::ImgVec::new(pixels.clone(), 2, 2);

        let encoded = crate::encode::encode_rgb16(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB).unwrap(),
            None,
            &EncodeConfig::default(),
            None,
        )
        .unwrap();

        // Verify PNG signature
        assert_eq!(
            &encoded[..8],
            &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]
        );

        // Decode and verify exact values
        let decoded = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();
        assert_eq!(decoded.info.width, 2);
        assert_eq!(decoded.info.height, 2);
        assert_eq!(decoded.info.bit_depth, 16);

        let img = decoded
            .pixels
            .as_view()
            .as_imgref::<Rgb<u16>>()
            .expect("expected Rgb16");
        for (i, (orig, dec)) in pixels.iter().zip(img.pixels()).enumerate() {
            assert_eq!(
                *orig, dec,
                "pixel {i} mismatch: expected {orig:?}, got {dec:?}"
            );
        }
    }

    #[test]
    fn rgba16_roundtrip() {
        let pixels = vec![
            Rgba::<u16> {
                r: 0x0102,
                g: 0x0304,
                b: 0x0506,
                a: 0xFFFF,
            },
            Rgba {
                r: 65535,
                g: 0,
                b: 0,
                a: 32768,
            },
            Rgba {
                r: 0,
                g: 0,
                b: 0,
                a: 0,
            },
            Rgba {
                r: 65535,
                g: 65535,
                b: 65535,
                a: 65535,
            },
        ];
        let img = imgref::ImgVec::new(pixels.clone(), 2, 2);

        let encoded = crate::encode::encode_rgba16(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            None,
            &EncodeConfig::default(),
            None,
        )
        .unwrap();

        let decoded = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();
        assert_eq!(decoded.info.bit_depth, 16);

        let img = decoded
            .pixels
            .as_view()
            .as_imgref::<Rgba<u16>>()
            .expect("expected Rgba16");
        for (i, (orig, dec)) in pixels.iter().zip(img.pixels()).enumerate() {
            assert_eq!(
                *orig, dec,
                "pixel {i} mismatch: expected {orig:?}, got {dec:?}"
            );
        }
    }

    #[test]
    fn gray16_roundtrip() {
        let pixels = vec![Gray::<u16>(0), Gray(1000), Gray(32768), Gray(65535)];
        let img = imgref::ImgVec::new(pixels.clone(), 2, 2);

        let encoded = crate::encode::encode_gray16(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::GRAY_SRGB)
                .unwrap(),
            None,
            &EncodeConfig::default(),
            None,
        )
        .unwrap();

        let decoded = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();
        assert_eq!(decoded.info.bit_depth, 16);

        let img = decoded
            .pixels
            .as_view()
            .as_imgref::<Gray<u16>>()
            .expect("expected Gray16");
        for (i, (orig, dec)) in pixels.iter().zip(img.pixels()).enumerate() {
            assert_eq!(
                *orig, dec,
                "pixel {i} mismatch: expected {orig:?}, got {dec:?}"
            );
        }
    }

    #[test]
    fn rgb16_metadata_roundtrip() {
        let pixels = vec![
            Rgb::<u16> {
                r: 100,
                g: 200,
                b: 300
            };
            4
        ];
        let img = imgref::ImgVec::new(pixels, 2, 2);

        let fake_icc = vec![0x42u8; 200];
        let exif_data = b"Exif\0\0test_exif";
        let xmp_data = b"<x:xmpmeta>test</x:xmpmeta>";
        let meta = Metadata::none()
            .with_icc(fake_icc.as_slice())
            .with_exif(exif_data.as_slice())
            .with_xmp(xmp_data.as_slice());

        let encoded = crate::encode::encode_rgb16(
            zenpixels::PixelView::from_imgref(
                img.as_ref(),
                zenpixels::ColorSpace::untagged(3, zenpixels::AlphaMode::None),
            )
            .unwrap(),
            Some(&meta),
            &EncodeConfig::default(),
            None,
        )
        .unwrap();

        let decoded = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();
        assert_eq!(
            decoded.info.icc_profile.as_deref(),
            Some(fake_icc.as_slice())
        );
        assert_eq!(decoded.info.exif.as_deref(), Some(exif_data.as_slice()));
        assert_eq!(decoded.info.xmp.as_deref(), Some(xmp_data.as_slice()));
    }

    #[test]
    fn truecolor_zenflate_rgb8_roundtrip() {
        // Verify that 8-bit truecolor now goes through zenflate (not flate2)
        let pixels = vec![
            Rgb::<u8> {
                r: 128,
                g: 64,
                b: 32,
            },
            Rgb { r: 0, g: 255, b: 0 },
            Rgb {
                r: 255,
                g: 255,
                b: 255,
            },
            Rgb { r: 0, g: 0, b: 0 },
        ];
        let img = imgref::ImgVec::new(pixels.clone(), 2, 2);

        let encoded = crate::encode::encode_rgb8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB).unwrap(),
            None,
            &EncodeConfig::default(),
            None,
        )
        .unwrap();

        let decoded = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();
        assert_eq!(decoded.info.width, 2);
        assert_eq!(decoded.info.height, 2);

        let img = decoded
            .pixels
            .as_view()
            .as_imgref::<Rgb<u8>>()
            .expect("expected Rgb8");
        for (orig, dec) in pixels.iter().zip(img.pixels()) {
            assert_eq!(*orig, dec);
        }
    }

    #[test]
    fn truecolor_zenflate_rgba8_roundtrip() {
        let pixels = vec![
            Rgba::<u8> {
                r: 100,
                g: 150,
                b: 200,
                a: 128,
            },
            Rgba {
                r: 0,
                g: 0,
                b: 0,
                a: 0,
            },
            Rgba {
                r: 255,
                g: 255,
                b: 255,
                a: 255,
            },
            Rgba {
                r: 1,
                g: 2,
                b: 3,
                a: 4,
            },
        ];
        let img = imgref::ImgVec::new(pixels.clone(), 2, 2);

        let encoded = crate::encode::encode_rgba8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            None,
            &EncodeConfig::default(),
            None,
        )
        .unwrap();

        let decoded = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();
        let img = decoded
            .pixels
            .as_view()
            .as_imgref::<Rgba<u8>>()
            .expect("expected Rgba8");
        for (orig, dec) in pixels.iter().zip(img.pixels()) {
            assert_eq!(*orig, dec);
        }
    }

    #[test]
    fn truecolor_zenflate_gray8_roundtrip() {
        let pixels = vec![Gray(0u8), Gray(128), Gray(255), Gray(1)];
        let img = imgref::ImgVec::new(pixels.clone(), 2, 2);

        let encoded = crate::encode::encode_gray8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::GRAY_SRGB)
                .unwrap(),
            None,
            &EncodeConfig::default(),
            None,
        )
        .unwrap();

        let decoded = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();
        let img = decoded
            .pixels
            .as_view()
            .as_imgref::<Gray<u8>>()
            .expect("expected Gray8");
        for (orig, dec) in pixels.iter().zip(img.pixels()) {
            assert_eq!(*orig, dec);
        }
    }

    #[test]
    fn subbyte_gray_1bit_roundtrip() {
        // 4x2 RGBA image: black and white only → should encode as 1-bit gray
        let mut pixels = Vec::new();
        for i in 0..8 {
            let v = if i % 2 == 0 { 0u8 } else { 255u8 };
            pixels.push(Rgba {
                r: v,
                g: v,
                b: v,
                a: 255,
            });
        }
        let img = imgref::ImgVec::new(pixels.clone(), 4, 2);

        let encoded = crate::encode::encode_rgba8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            None,
            &EncodeConfig::default(),
            None,
        )
        .unwrap();

        let decoded = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();
        // Verify pixel-exact roundtrip (decoded may be Gray or RGBA)
        let decoded_rgba = to_rgba8(decoded.pixels);
        let decoded_img = decoded_rgba.as_ref();
        for (i, (orig, dec)) in pixels.iter().zip(decoded_img.pixels()).enumerate() {
            assert_eq!(
                (orig.r, orig.g, orig.b, orig.a),
                (dec.r, dec.g, dec.b, dec.a),
                "pixel {i} mismatch"
            );
        }
    }

    #[test]
    fn subbyte_gray_4bit_roundtrip() {
        // Gray values: 0, 17, 34, ..., 255 (all divisible by 17) → 4-bit gray
        let mut pixels = Vec::new();
        for i in 0..16 {
            let v = (i * 17) as u8;
            pixels.push(Rgba {
                r: v,
                g: v,
                b: v,
                a: 255,
            });
        }
        let img = imgref::ImgVec::new(pixels.clone(), 4, 4);

        let encoded = crate::encode::encode_rgba8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            None,
            &EncodeConfig::default(),
            None,
        )
        .unwrap();

        let decoded = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();
        let decoded_rgba = to_rgba8(decoded.pixels);
        let decoded_img = decoded_rgba.as_ref();
        for (i, (orig, dec)) in pixels.iter().zip(decoded_img.pixels()).enumerate() {
            assert_eq!(
                (orig.r, orig.g, orig.b, orig.a),
                (dec.r, dec.g, dec.b, dec.a),
                "pixel {i} mismatch"
            );
        }
    }

    #[test]
    fn rgba_trns_gray_roundtrip() {
        // 10x10 grayscale RGBA with one transparent color
        // Transparent gray=0 (unique — doesn't appear opaque)
        let mut pixels = Vec::new();
        for i in 0..100 {
            if i == 0 {
                pixels.push(Rgba {
                    r: 0,
                    g: 0,
                    b: 0,
                    a: 0,
                }); // transparent
            } else {
                let v = ((i % 15) * 17 + 17) as u8; // 17..255, avoids 0
                pixels.push(Rgba {
                    r: v,
                    g: v,
                    b: v,
                    a: 255,
                });
            }
        }
        let img = imgref::ImgVec::new(pixels.clone(), 10, 10);

        let encoded = crate::encode::encode_rgba8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            None,
            &EncodeConfig::default(),
            None,
        )
        .unwrap();

        let decoded = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();
        let decoded_rgba = to_rgba8(decoded.pixels);
        let decoded_img = decoded_rgba.as_ref();
        for (i, (orig, dec)) in pixels.iter().zip(decoded_img.pixels()).enumerate() {
            if orig.a == 0 && dec.a == 0 {
                continue; // both transparent, RGB may differ
            }
            assert_eq!(
                (orig.r, orig.g, orig.b, orig.a),
                (dec.r, dec.g, dec.b, dec.a),
                "pixel {i} mismatch"
            );
        }
    }

    #[test]
    fn rgba_trns_rgb_roundtrip() {
        // >256 unique colors with one transparent color → should use RGB+tRNS
        let mut pixels = Vec::new();
        for r in 0..20u8 {
            for g in 0..21u8 {
                let b = 128u8;
                pixels.push(Rgba {
                    r: r.wrapping_mul(13),
                    g: g.wrapping_mul(12),
                    b,
                    a: 255,
                });
            }
        }
        // Make first pixel transparent with unique RGB
        pixels[0] = Rgba {
            r: 3,
            g: 7,
            b: 11,
            a: 0,
        };
        let w = 20;
        let h = pixels.len() / w;
        let img = imgref::ImgVec::new(pixels.clone(), w, h);

        let encoded = crate::encode::encode_rgba8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            None,
            &EncodeConfig::default(),
            None,
        )
        .unwrap();

        let decoded = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();
        let decoded_rgba = to_rgba8(decoded.pixels);
        let decoded_img = decoded_rgba.as_ref();
        for (i, (orig, dec)) in pixels.iter().zip(decoded_img.pixels()).enumerate() {
            if orig.a == 0 && dec.a == 0 {
                continue;
            }
            assert_eq!(
                (orig.r, orig.g, orig.b, orig.a),
                (dec.r, dec.g, dec.b, dec.a),
                "pixel {i} mismatch"
            );
        }
    }

    #[test]
    fn zencodec_u16_encode_decode() {
        // Test the zencodec trait path for U16
        let pixels = vec![
            Rgb::<u16> {
                r: 100,
                g: 200,
                b: 300,
            };
            4
        ];
        let img = imgref::ImgVec::new(pixels.clone(), 2, 2);

        let enc = PngEncoderConfig::new();
        let slice = crate::pixel::view_from_imgref(img.as_ref()).unwrap();
        use zencodec::encode::Encoder;
        let output = enc.job().encoder().unwrap().encode(slice).unwrap();
        assert_eq!(output.format(), ImageFormat::Png);

        // Decode back into U16
        let dec = PngDecoderConfig::new();
        let mut dst = imgref::ImgVec::new(vec![Rgb::<u16> { r: 0, g: 0, b: 0 }; 4], 2, 2);
        dec.decode_into_rgb16(
            output.data(),
            zenpixels::PixelViewMut::from_imgref_mut(dst.as_mut(), zenpixels::ColorSpace::SRGB)
                .unwrap(),
        )
        .unwrap();
        for (orig, dec) in pixels.iter().zip(dst.buf().iter()) {
            assert_eq!(orig, dec);
        }
    }

    #[test]
    fn srgb_suppresses_gama_chrm() {
        // PNGv3 precedence: sRGB suppresses gAMA and cHRM in output
        use crate::decode::PngChromaticities;

        let pixels = vec![
            Rgb::<u8> {
                r: 128,
                g: 64,
                b: 32
            };
            4
        ];
        let img = imgref::ImgVec::new(pixels, 2, 2);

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

        let config = crate::encode::EncodeConfig {
            source_gamma: Some(45455),
            srgb_intent: Some(0), // Perceptual
            chromaticities: Some(chrm),
            ..Default::default()
        };

        let encoded = crate::encode::encode_rgb8(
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
        let decoded = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();

        // sRGB is written, gAMA and cHRM are suppressed
        assert_eq!(decoded.info.srgb_intent, Some(0));
        assert_eq!(decoded.info.source_gamma, None);
        assert!(decoded.info.chromaticities.is_none());
    }

    #[test]
    fn gama_chrm_roundtrip_without_srgb() {
        // gAMA + cHRM round-trip when no higher-priority chunk is present
        use crate::decode::PngChromaticities;

        let pixels = vec![
            Rgb::<u8> {
                r: 128,
                g: 64,
                b: 32
            };
            4
        ];
        let img = imgref::ImgVec::new(pixels, 2, 2);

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

        let config = crate::encode::EncodeConfig {
            source_gamma: Some(45455),
            chromaticities: Some(chrm),
            ..Default::default()
        };

        let encoded = crate::encode::encode_rgb8(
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
        let decoded = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();

        assert_eq!(decoded.info.source_gamma, Some(45455));
        assert!(decoded.info.srgb_intent.is_none());
        let dc = decoded.info.chromaticities.expect("cHRM missing");
        assert_eq!(dc.white_x, 31270);
        assert_eq!(dc.white_y, 32900);
        assert_eq!(dc.red_x, 64000);
        assert_eq!(dc.red_y, 33000);
        assert_eq!(dc.green_x, 30000);
        assert_eq!(dc.green_y, 60000);
        assert_eq!(dc.blue_x, 15000);
        assert_eq!(dc.blue_y, 6000);
    }

    #[test]
    fn cicp_suppresses_srgb_gama_chrm() {
        // PNGv3 precedence: cICP suppresses sRGB, gAMA, cHRM
        use crate::decode::PngChromaticities;
        use zencodec::{Cicp, Metadata};

        let pixels = vec![
            Rgb::<u8> {
                r: 128,
                g: 64,
                b: 32
            };
            4
        ];
        let img = imgref::ImgVec::new(pixels, 2, 2);

        let cicp = Cicp::new(9, 16, 0, true);
        let meta = Metadata::none().with_cicp(cicp);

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

        let config = crate::encode::EncodeConfig {
            source_gamma: Some(45455),
            srgb_intent: Some(0),
            chromaticities: Some(chrm),
            ..Default::default()
        };

        let encoded = crate::encode::encode_rgb8(
            zenpixels::PixelView::from_imgref(
                img.as_ref(),
                zenpixels::ColorSpace::untagged(3, zenpixels::AlphaMode::None),
            )
            .unwrap(),
            Some(&meta),
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();

        // cICP present, everything else suppressed
        assert!(decoded.info.cicp.is_some());
        assert_eq!(decoded.info.srgb_intent, None);
        assert_eq!(decoded.info.source_gamma, None);
        assert!(decoded.info.chromaticities.is_none());
    }

    #[test]
    fn decode_reports_exif_orientation() {
        // A PNG carrying an eXIf chunk whose Orientation tag is 6 (Rotate90) must
        // be reported as `Orientation::Rotate90` on the zencodec decode path.
        // PNG never bakes pixels upright, so the stored tag is surfaced verbatim.
        use zencodec::{Metadata, Orientation};

        // Minimal valid TIFF/EXIF blob: little-endian, one IFD0 entry holding the
        // Orientation tag (0x0112) as a SHORT with value 6.
        let exif: alloc::vec::Vec<u8> = alloc::vec![
            b'I', b'I', 42, 0, 8, 0, 0, 0, // header: LE, magic 42, IFD0 @ offset 8
            1, 0, // entry count = 1
            0x12, 0x01, 3, 0, 1, 0, 0, 0, // tag 0x0112, type SHORT, count 1
            6, 0, 0, 0, // value 6 (Rotate90)
            0, 0, 0, 0, // next IFD = 0
        ];
        // Sanity: the helper itself recognizes this blob.
        assert_eq!(
            zencodec::helpers::parse_exif_orientation(&exif),
            Some(Orientation::Rotate90),
        );

        let pixels = vec![
            Rgb::<u8> {
                r: 10,
                g: 20,
                b: 30
            };
            4
        ];
        let img = imgref::ImgVec::new(pixels, 2, 2);
        let meta = Metadata::none().with_exif(exif.as_slice());

        let encoded = crate::encode::encode_rgb8(
            zenpixels::PixelView::from_imgref(
                img.as_ref(),
                zenpixels::ColorSpace::untagged(3, zenpixels::AlphaMode::None),
            )
            .unwrap(),
            Some(&meta),
            &EncodeConfig::default(),
            None,
        )
        .unwrap();

        // Decode through the zencodec path so `convert_info` runs.
        let decoded = PngDecoderConfig::new().decode(&encoded).unwrap();
        assert_eq!(
            decoded.info().orientation,
            Orientation::Rotate90,
            "decoder must surface the stored eXIf Orientation tag",
        );
        // The eXIf blob itself is preserved verbatim alongside.
        assert_eq!(
            decoded.info().embedded_metadata.exif.as_deref(),
            Some(exif.as_slice())
        );
    }

    #[test]
    fn decode_without_exif_reports_identity_orientation() {
        // No eXIf chunk → orientation stays the default Identity.
        use zencodec::Orientation;

        let pixels = vec![Rgb::<u8> { r: 1, g: 2, b: 3 }; 4];
        let img = imgref::ImgVec::new(pixels, 2, 2);

        let encoded = crate::encode::encode_rgb8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB).unwrap(),
            None,
            &EncodeConfig::default(),
            None,
        )
        .unwrap();

        let decoded = PngDecoderConfig::new().decode(&encoded).unwrap();
        assert_eq!(decoded.info().orientation, Orientation::Identity);
    }

    #[test]
    fn decode_orientation_hint_correct_vs_preserve_and_push_parity() {
        use zencodec::decode::{Decode, DecodeJob, DecodeRowSink, DecoderConfig, SinkError};
        use zencodec::{Metadata, Orientation, OrientationHint};

        // Minimal valid TIFF/EXIF blob: little-endian, IFD0 Orientation = 6 (Rotate90).
        let exif: alloc::vec::Vec<u8> = alloc::vec![
            b'I', b'I', 42, 0, 8, 0, 0, 0, // header: LE, magic 42, IFD0 @ offset 8
            1, 0, // entry count = 1
            0x12, 0x01, 3, 0, 1, 0, 0, 0, // tag 0x0112, type SHORT, count 1
            6, 0, 0, 0, // value 6 (Rotate90)
            0, 0, 0, 0, // next IFD = 0
        ];

        // Distinct 3x2 pixels so rotation is unambiguous:
        // row 0: [A, B, C]
        // row 1: [D, E, F]
        let a = Rgb::<u8> {
            r: 10,
            g: 20,
            b: 30,
        };
        let b = Rgb::<u8> {
            r: 40,
            g: 50,
            b: 60,
        };
        let c = Rgb::<u8> {
            r: 70,
            g: 80,
            b: 90,
        };
        let d = Rgb::<u8> {
            r: 110,
            g: 120,
            b: 130,
        };
        let e = Rgb::<u8> {
            r: 140,
            g: 150,
            b: 160,
        };
        let f = Rgb::<u8> {
            r: 170,
            g: 180,
            b: 190,
        };
        let img = imgref::ImgVec::new(vec![a, b, c, d, e, f], 3, 2);
        let meta = Metadata::none().with_exif(exif.as_slice());

        let encoded = crate::encode::encode_rgb8(
            zenpixels::PixelView::from_imgref(
                img.as_ref(),
                zenpixels::ColorSpace::untagged(3, zenpixels::AlphaMode::None),
            )
            .unwrap(),
            Some(&meta),
            &EncodeConfig::default(),
            None,
        )
        .unwrap();

        #[derive(Default)]
        struct CollectSink {
            width: u32,
            height: u32,
            desc: Option<PixelFormat>,
            rows: Vec<u8>,
            strip: Vec<u8>,
            strip_rows: u32,
        }
        impl CollectSink {
            fn flush(&mut self) {
                let row = self.width as usize
                    * self
                        .desc
                        .as_ref()
                        .map_or(0, |d| d.layout().bytes_per_pixel());
                for r in 0..self.strip_rows as usize {
                    self.rows
                        .extend_from_slice(&self.strip[r * row..(r + 1) * row]);
                }
                self.strip_rows = 0;
            }
        }
        impl DecodeRowSink for CollectSink {
            fn begin(&mut self, w: u32, h: u32, d: PixelFormat) -> Result<(), SinkError> {
                self.width = w;
                self.height = h;
                self.desc = Some(d);
                Ok(())
            }
            fn provide_next_buffer(
                &mut self,
                strip: zencodec::decode::RowStrip,
                descriptor: &PixelFormat,
            ) -> Result<PixelViewMut<'_>, SinkError> {
                self.flush();
                let row = strip.width as usize * descriptor.layout().bytes_per_pixel();
                self.strip.clear();
                self.strip.resize(row * strip.height as usize, 0);
                self.strip_rows = strip.height;
                Ok(PixelViewMut::new(
                    &mut self.strip,
                    strip.width,
                    strip.height,
                    row,
                    descriptor.clone(),
                )
                .unwrap())
            }
            fn finish(&mut self) -> Result<(), SinkError> {
                self.flush();
                Ok(())
            }
        }

        // Preserve: stored 3x2 pixels untouched, metadata reports Rotate90.
        let preserve_job = PngDecoderConfig::new()
            .job()
            .with_orientation(OrientationHint::Preserve);
        let preserve_probe = preserve_job.probe(&encoded).unwrap();
        assert_eq!((preserve_probe.width, preserve_probe.height), (3, 2));
        assert_eq!(preserve_probe.orientation, Orientation::Rotate90);
        let preserve_out_info = preserve_job.output_info(&encoded).unwrap();
        assert_eq!((preserve_out_info.width, preserve_out_info.height), (3, 2));
        assert_eq!(preserve_out_info.orientation_applied, Orientation::Identity);
        let preserve_dec = preserve_job
            .decoder(Cow::Borrowed(&encoded), &[])
            .unwrap()
            .decode()
            .unwrap();
        assert_eq!((preserve_dec.width(), preserve_dec.height()), (3, 2));
        assert_eq!(preserve_dec.info().orientation, Orientation::Rotate90);
        let expected_preserve: Vec<u8> = [a, b, c, d, e, f]
            .iter()
            .flat_map(|p| [p.r, p.g, p.b])
            .collect();
        assert_eq!(
            preserve_dec.pixels().as_contiguous_bytes().unwrap(),
            expected_preserve
        );

        // Push decoder Preserve parity.
        let mut sink_preserve = CollectSink::default();
        let push_preserve = PngDecoderConfig::new()
            .job()
            .with_orientation(OrientationHint::Preserve)
            .push_decoder(Cow::Borrowed(&encoded), &mut sink_preserve, &[])
            .unwrap();
        assert_eq!((push_preserve.width, push_preserve.height), (3, 2));
        assert_eq!(push_preserve.orientation_applied, Orientation::Identity);
        assert_eq!(sink_preserve.rows, expected_preserve);

        // Correct: 90 deg CW rotates 3x2 -> 2x3:
        // row 0: [D, A]
        // row 1: [E, B]
        // row 2: [F, C]
        let correct_job = PngDecoderConfig::new()
            .job()
            .with_orientation(OrientationHint::Correct);
        let correct_probe = correct_job.probe(&encoded).unwrap();
        assert_eq!((correct_probe.width, correct_probe.height), (2, 3));
        assert_eq!(correct_probe.orientation, Orientation::Identity);
        let correct_out_info = correct_job.output_info(&encoded).unwrap();
        assert_eq!((correct_out_info.width, correct_out_info.height), (2, 3));
        assert_eq!(correct_out_info.orientation_applied, Orientation::Rotate90);
        let correct_dec = correct_job
            .decoder(Cow::Borrowed(&encoded), &[])
            .unwrap()
            .decode()
            .unwrap();
        assert_eq!((correct_dec.width(), correct_dec.height()), (2, 3));
        assert_eq!(correct_dec.info().orientation, Orientation::Identity);
        let expected_correct: Vec<u8> = [d, a, e, b, f, c]
            .iter()
            .flat_map(|p| [p.r, p.g, p.b])
            .collect();
        assert_eq!(
            correct_dec.pixels().as_contiguous_bytes().unwrap(),
            expected_correct
        );

        // Push decoder Correct parity (bit-identical with full-frame decoder).
        let mut sink_correct = CollectSink::default();
        let push_correct = PngDecoderConfig::new()
            .job()
            .with_orientation(OrientationHint::Correct)
            .push_decoder(Cow::Borrowed(&encoded), &mut sink_correct, &[])
            .unwrap();
        assert_eq!((push_correct.width, push_correct.height), (2, 3));
        assert_eq!(push_correct.orientation_applied, Orientation::Rotate90);
        assert_eq!((sink_correct.width, sink_correct.height), (2, 3));
        assert_eq!(sink_correct.rows, expected_correct);

        // CorrectAndTransform(Rotate270) composes Rotate90.then(Rotate270) = Identity.
        let composed_dec = PngDecoderConfig::new()
            .job()
            .with_orientation(OrientationHint::CorrectAndTransform(Orientation::Rotate270))
            .decoder(Cow::Borrowed(&encoded), &[])
            .unwrap()
            .decode()
            .unwrap();
        assert_eq!((composed_dec.width(), composed_dec.height()), (3, 2));
        assert_eq!(composed_dec.info().orientation, Orientation::Identity);
        assert_eq!(
            composed_dec.pixels().as_contiguous_bytes().unwrap(),
            expected_preserve
        );

        // ExactTransform(FlipH) ignores EXIF Rotate90 and flips rows horizontally.
        let exact_dec = PngDecoderConfig::new()
            .job()
            .with_orientation(OrientationHint::ExactTransform(Orientation::FlipH))
            .decoder(Cow::Borrowed(&encoded), &[])
            .unwrap()
            .decode()
            .unwrap();
        assert_eq!((exact_dec.width(), exact_dec.height()), (3, 2));
        assert_eq!(exact_dec.info().orientation, Orientation::Identity);
        let expected_fliph: Vec<u8> = [c, b, a, f, e, d]
            .iter()
            .flat_map(|p| [p.r, p.g, p.b])
            .collect();
        assert_eq!(
            exact_dec.pixels().as_contiguous_bytes().unwrap(),
            expected_fliph
        );
    }

    #[test]
    fn iccp_suppresses_srgb_gama_chrm() {
        // PNGv3 precedence: iCCP suppresses sRGB, gAMA, cHRM
        use crate::decode::PngChromaticities;
        use zencodec::Metadata;

        let pixels = vec![
            Rgb::<u8> {
                r: 128,
                g: 64,
                b: 32
            };
            4
        ];
        let img = imgref::ImgVec::new(pixels, 2, 2);

        // Minimal valid ICC profile (just needs to be non-empty for the test)
        // Use a real sRGB profile header so iCCP decompression works
        // Minimal byte sequence — just needs to survive zlib round-trip
        let srgb_icc: &[u8] = &[0u8; 128];
        let meta = Metadata::none().with_icc(srgb_icc);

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

        let config = crate::encode::EncodeConfig {
            source_gamma: Some(45455),
            srgb_intent: Some(0),
            chromaticities: Some(chrm),
            ..Default::default()
        };

        let encoded = crate::encode::encode_rgb8(
            zenpixels::PixelView::from_imgref(
                img.as_ref(),
                zenpixels::ColorSpace::untagged(3, zenpixels::AlphaMode::None),
            )
            .unwrap(),
            Some(&meta),
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();

        // iCCP present, sRGB/gAMA/cHRM suppressed
        assert!(decoded.info.icc_profile.is_some());
        assert_eq!(decoded.info.srgb_intent, None);
        assert_eq!(decoded.info.source_gamma, None);
        assert!(decoded.info.chromaticities.is_none());
    }

    #[test]
    fn cicp_with_iccp_fallback() {
        // PNGv3: cICP + iCCP both written (iCCP as fallback for limited cICP support)
        use zencodec::{Cicp, Metadata};

        let pixels = vec![
            Rgb::<u8> {
                r: 128,
                g: 64,
                b: 32
            };
            4
        ];
        let img = imgref::ImgVec::new(pixels, 2, 2);

        let cicp = Cicp::new(1, 13, 0, true);
        // Minimal byte sequence — just needs to survive zlib round-trip
        let srgb_icc: &[u8] = &[0u8; 128];
        let meta = Metadata::none().with_cicp(cicp).with_icc(srgb_icc);

        let config = crate::encode::EncodeConfig::default();

        let encoded = crate::encode::encode_rgb8(
            zenpixels::PixelView::from_imgref(
                img.as_ref(),
                zenpixels::ColorSpace::untagged(3, zenpixels::AlphaMode::None),
            )
            .unwrap(),
            Some(&meta),
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();

        // Both cICP and iCCP present
        assert!(decoded.info.cicp.is_some());
        assert!(decoded.info.icc_profile.is_some());
        // sRGB/gAMA/cHRM suppressed
        assert_eq!(decoded.info.srgb_intent, None);
        assert_eq!(decoded.info.source_gamma, None);
        assert!(decoded.info.chromaticities.is_none());
    }

    #[test]
    fn hdr_metadata_always_written_with_cicp() {
        // mDCV and cLLi always written alongside cICP
        use zencodec::{Cicp, Metadata};
        use zenpixels::hdr::{ContentLightLevel, MasteringDisplay};

        let pixels = vec![
            Rgb::<u8> {
                r: 128,
                g: 64,
                b: 32
            };
            4
        ];
        let img = imgref::ImgVec::new(pixels, 2, 2);

        let cicp = Cicp::new(9, 16, 0, true);
        let clli = ContentLightLevel::new(1000, 400);
        let mdcv = MasteringDisplay::new(
            [[0.708, 0.292], [0.170, 0.797], [0.131, 0.046]],
            [0.3127, 0.3290],
            1000.0,
            0.005,
        );
        let meta = Metadata::none()
            .with_cicp(cicp)
            .with_content_light_level(clli)
            .with_mastering_display(mdcv);

        let config = crate::encode::EncodeConfig {
            source_gamma: Some(45455),
            srgb_intent: Some(0),
            ..Default::default()
        };

        let encoded = crate::encode::encode_rgb8(
            zenpixels::PixelView::from_imgref(
                img.as_ref(),
                zenpixels::ColorSpace::untagged(3, zenpixels::AlphaMode::None),
            )
            .unwrap(),
            Some(&meta),
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();

        // cICP + HDR metadata present
        assert!(decoded.info.cicp.is_some());
        assert!(decoded.info.content_light_level.is_some());
        assert!(decoded.info.mastering_display.is_some());
        // sRGB/gAMA suppressed by cICP
        assert_eq!(decoded.info.srgb_intent, None);
        assert_eq!(decoded.info.source_gamma, None);
    }

    #[test]
    fn chrm_negative_values_roundtrip() {
        // Wide-gamut spaces can have negative chromaticity values
        use crate::decode::PngChromaticities;

        let pixels = vec![
            Rgb::<u8> {
                r: 128,
                g: 64,
                b: 32
            };
            4
        ];
        let img = imgref::ImgVec::new(pixels, 2, 2);

        // ACES AP1 has a negative blue_x primary
        let chrm = PngChromaticities {
            white_x: 32168,
            white_y: 33767,
            red_x: 71300,
            red_y: 29300,
            green_x: 16500,
            green_y: 83000,
            blue_x: -12800, // negative — imaginary primary
            blue_y: 4400,
        };

        let config = crate::encode::EncodeConfig {
            source_gamma: Some(100000), // linear
            chromaticities: Some(chrm),
            ..Default::default()
        };

        let encoded = crate::encode::encode_rgb8(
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
        let decoded = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();

        let dc = decoded.info.chromaticities.expect("cHRM missing");
        assert_eq!(dc.blue_x, -12800);
        assert_eq!(dc.blue_y, 4400);
        assert_eq!(dc.white_x, 32168);
    }

    #[test]
    fn cicp_roundtrip() {
        use zencodec::{Cicp, Metadata};

        let pixels = vec![
            Rgb::<u8> {
                r: 128,
                g: 64,
                b: 32
            };
            4
        ];
        let img = imgref::ImgVec::new(pixels, 2, 2);

        let cicp = Cicp::new(9, 16, 0, true); // BT.2020 primaries, PQ transfer, Identity matrix (PNG requirement)
        let meta = Metadata::none().with_cicp(cicp);
        let config = crate::encode::EncodeConfig::default();

        let encoded = crate::encode::encode_rgb8(
            zenpixels::PixelView::from_imgref(
                img.as_ref(),
                zenpixels::ColorSpace::untagged(3, zenpixels::AlphaMode::None),
            )
            .unwrap(),
            Some(&meta),
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();

        let dc = decoded.info.cicp.expect("cICP missing");
        assert_eq!(dc.color_primaries, 9);
        assert_eq!(dc.transfer_characteristics, 16);
        assert_eq!(dc.matrix_coefficients, 0);
        assert!(dc.full_range);
    }

    #[test]
    fn clli_mdcv_roundtrip() {
        use zencodec::{Cicp, Metadata};
        use zenpixels::hdr::{ContentLightLevel, MasteringDisplay};

        let pixels = vec![
            Rgb::<u8> {
                r: 128,
                g: 64,
                b: 32
            };
            4
        ];
        let img = imgref::ImgVec::new(pixels, 2, 2);

        let clli = ContentLightLevel::new(1000, 400);
        let mdcv = MasteringDisplay::new(
            [[0.708, 0.292], [0.170, 0.797], [0.131, 0.046]], // R, G, B primaries (CIE xy)
            [0.3127, 0.3290],                                 // white point (CIE xy)
            1000.0,                                           // max luminance (cd/m²)
            0.005,                                            // min luminance (cd/m²)
        );
        // mDCV requires an accompanying cICP per PNG-3 §11.3.2.7, so tag the image
        // as BT.2020 PQ — the canonical HDR10 pairing for mDCV + cLLi metadata.
        let meta = Metadata::none()
            .with_cicp(Cicp::new(9, 16, 0, true))
            .with_content_light_level(clli)
            .with_mastering_display(mdcv);
        let config = crate::encode::EncodeConfig::default();

        let encoded = crate::encode::encode_rgb8(
            zenpixels::PixelView::from_imgref(
                img.as_ref(),
                zenpixels::ColorSpace::untagged(3, zenpixels::AlphaMode::None),
            )
            .unwrap(),
            Some(&meta),
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();

        let dc = decoded.info.content_light_level.expect("cLLi missing");
        assert_eq!(dc.max_content_light_level, 1000);
        assert_eq!(dc.max_frame_average_light_level, 400);

        let dm = decoded.info.mastering_display.expect("mDCV missing");
        // Values roundtrip through PNG u16 (0.00002 units) and u32 (0.0001 cd/m² units)
        assert_eq!(
            dm.primaries_xy,
            [[0.708, 0.292], [0.170, 0.797], [0.131, 0.046]]
        );
        assert_eq!(dm.white_point_xy, [0.3127, 0.3290]);
        assert_eq!(dm.max_luminance, 1000.0);
        assert_eq!(dm.min_luminance, 0.005);

        // The accompanying cICP (required for a conformant mDCV) roundtrips too.
        let dcicp = decoded.info.cicp.expect("cICP missing");
        assert_eq!(dcicp.color_primaries, 9);
        assert_eq!(dcicp.transfer_characteristics, 16);
        assert_eq!(dcicp.matrix_coefficients, 0);
    }

    // ── Real-file roundtrip tests ────────────────────────────────────

    /// Decode a real PNG with gAMA+cHRM (no sRGB), re-encode preserving
    /// the color metadata, decode again, and verify exact roundtrip.
    #[test]
    #[ignore]
    fn real_file_gama_chrm_roundtrip() {
        let corpus = std::env::var("CODEC_CORPUS_DIR")
            .unwrap_or_else(|_| "/home/lilith/work/codec-corpus".to_string());
        let path = format!("{corpus}/imageflow/test_inputs/frymire.png");
        let data = std::fs::read(&path).expect("frymire.png not found");

        // Decode original
        let orig = crate::decode::decode(&data, &PngDecodeConfig::none(), None).unwrap();
        let gamma = orig
            .info
            .source_gamma
            .expect("frymire.png should have gAMA");
        let chrm = orig
            .info
            .chromaticities
            .expect("frymire.png should have cHRM");
        assert!(
            orig.info.srgb_intent.is_none(),
            "frymire.png should NOT have sRGB"
        );

        // gamma=0.45454 (raw u32=45454)
        assert_eq!(gamma, 45454);

        // Re-encode with same metadata
        let config = crate::encode::EncodeConfig {
            source_gamma: Some(gamma),
            chromaticities: Some(chrm),
            ..Default::default()
        };
        let pixels = orig
            .pixels
            .as_view()
            .as_imgref::<Rgb<u8>>()
            .expect("frymire.png should decode as RGB8");
        let encoded = crate::encode::encode_rgb8(
            zenpixels::PixelView::from_imgref(pixels, zenpixels::ColorSpace::SRGB).unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();

        // Decode re-encoded
        let rt = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();
        assert_eq!(rt.info.source_gamma, Some(gamma));
        let rt_chrm = rt.info.chromaticities.expect("re-encoded should have cHRM");
        assert_eq!(rt_chrm, chrm);
        assert!(rt.info.srgb_intent.is_none());
    }

    /// Decode a real PNG with sRGB+gAMA+cHRM, re-encode, verify roundtrip.
    /// PNGv3 precedence: sRGB suppresses gAMA/cHRM in output.
    #[test]
    #[ignore]
    fn real_file_srgb_roundtrip() {
        let corpus = std::env::var("CODEC_CORPUS_DIR")
            .unwrap_or_else(|_| "/home/lilith/work/codec-corpus".to_string());
        let path = format!("{corpus}/imageflow/test_inputs/red-night.png");
        let data = std::fs::read(&path).expect("red-night.png not found");

        let orig = crate::decode::decode(&data, &PngDecodeConfig::none(), None).unwrap();
        let intent = orig
            .info
            .srgb_intent
            .expect("red-night.png should have sRGB");
        // Original file has gAMA+cHRM alongside sRGB (pre-PNGv3 practice)
        assert!(orig.info.source_gamma.is_some());
        assert!(orig.info.chromaticities.is_some());

        assert_eq!(intent, 0); // Perceptual

        // Re-encode with all color metadata
        let config = crate::encode::EncodeConfig {
            source_gamma: orig.info.source_gamma,
            srgb_intent: Some(intent),
            chromaticities: orig.info.chromaticities,
            ..Default::default()
        };
        let pixels = orig
            .pixels
            .as_view()
            .as_imgref::<Rgba<u8>>()
            .expect("red-night.png should decode as RGBA8");
        let encoded = crate::encode::encode_rgba8(
            zenpixels::PixelView::from_imgref(pixels, zenpixels::ColorSpace::SRGB_ALPHA).unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();

        let rt = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();
        // PNGv3: sRGB present → gAMA/cHRM suppressed in output
        assert_eq!(rt.info.srgb_intent, Some(0));
        assert_eq!(rt.info.source_gamma, None);
        assert!(rt.info.chromaticities.is_none());
    }

    /// Decode a real PNG with iCCP (Adobe RGB), re-encode preserving the
    /// ICC profile, verify the profile roundtrips.
    #[test]
    #[ignore]
    fn real_file_icc_roundtrip() {
        let corpus = std::env::var("CODEC_CORPUS_DIR")
            .unwrap_or_else(|_| "/home/lilith/work/codec-corpus".to_string());
        let path = format!("{corpus}/imageflow/test_inputs/shirt_transparent.png");
        let data = std::fs::read(&path).expect("shirt_transparent.png not found");

        let orig = crate::decode::decode(&data, &PngDecodeConfig::none(), None).unwrap();
        let icc = orig
            .info
            .icc_profile
            .as_ref()
            .expect("shirt_transparent.png should have iCCP");
        assert!(!icc.is_empty());

        // Re-encode with ICC profile
        let meta = zencodec::Metadata::none().with_icc(icc.as_slice());
        let config = crate::encode::EncodeConfig::default();
        let pixels = orig
            .pixels
            .as_view()
            .as_imgref::<Rgba<u8>>()
            .expect("shirt_transparent.png should decode as RGBA8");
        let encoded = crate::encode::encode_rgba8(
            zenpixels::PixelView::from_imgref(
                pixels,
                zenpixels::ColorSpace::untagged(4, zenpixels::AlphaMode::Straight),
            )
            .unwrap(),
            Some(&meta),
            &config,
            None,
        )
        .unwrap();

        let rt = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();
        let rt_icc = rt
            .info
            .icc_profile
            .as_ref()
            .expect("re-encoded should have iCCP");
        assert_eq!(icc, rt_icc);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn test_clic_0d154_roundtrip() {
        // Use the canonical CLIC source so CI exercises the round trip without
        // depending on a machine-local thumbnail cache.
        let corpus = match std::env::var_os("ZENPNG_CODEC_CORPUS") {
            Some(root) => std::path::PathBuf::from(root).join("clic2025/final-test"),
            None => codec_corpus::Corpus::new()
                .expect("initialize codec corpus")
                .github_repo("imazen/codec-corpus", "clic2025/final-test", "v1.1.0")
                .expect("fetch pinned CLIC 2025 test set"),
        };
        let path =
            corpus.join("0d154749c7771f58e89ad343653ec4e20d6f037da829f47f5598e5d0a4ab61f0.png");
        let data = std::fs::read(&path).unwrap_or_else(|e| panic!("reading {path:?}: {e}"));
        let decoded = crate::decode::decode(&data, &PngDecodeConfig::none(), None).unwrap();
        let info = &decoded.info;
        let rgb_pixels = decoded
            .pixels
            .as_view()
            .as_imgref::<Rgb<u8>>()
            .unwrap_or_else(|_| panic!("expected Rgb8, got {:?}", decoded.pixels.format()));

        for (name, comp) in [
            ("Fastest", crate::Compression::Fastest),
            ("Fast", crate::Compression::Fast),
            ("Balanced", crate::Compression::Balanced),
            ("Thorough", crate::Compression::Thorough),
            ("High", crate::Compression::High),
            ("Aggressive", crate::Compression::Aggressive),
        ] {
            let config = crate::EncodeConfig {
                source_gamma: info.source_gamma,
                srgb_intent: info.srgb_intent,
                chromaticities: info.chromaticities,
                compression: comp,
                ..Default::default()
            };
            let encoded = crate::encode::encode_rgb8(
                zenpixels::PixelView::from_imgref(rgb_pixels, zenpixels::ColorSpace::SRGB).unwrap(),
                None,
                &config,
                None,
            )
            .unwrap();
            let mut oracle = png::Decoder::new(std::io::Cursor::new(&encoded));
            oracle.set_transformations(png::Transformations::EXPAND);
            let mut oracle = oracle.read_info().unwrap_or_else(|e| panic!("{name}: {e}"));
            let mut pixels = vec![0; oracle.output_buffer_size().unwrap()];
            let output = oracle
                .next_frame(&mut pixels)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(output.color_type, png::ColorType::Rgb, "{name}");
            assert_eq!(
                (output.width, output.height),
                (info.width, info.height),
                "{name}"
            );
            let expected: Vec<_> = rgb_pixels
                .pixels()
                .flat_map(|pixel| [pixel.r, pixel.g, pixel.b])
                .collect();
            assert!(
                pixels[..output.buffer_size()] == expected,
                "{name}: CLIC pixels changed"
            );
        }
    }

    #[test]
    fn test_large_rgb8_roundtrip() {
        // Test with a 1024x1024 gradient image to catch compression bugs at ~3MiB
        let width = 1024usize;
        let height = 1024usize;
        let pixels: Vec<rgb::Rgb<u8>> = (0..width * height)
            .map(|i| {
                let x = i % width;
                let y = i / width;
                rgb::Rgb {
                    r: (x & 0xFF) as u8,
                    g: (y & 0xFF) as u8,
                    b: ((x + y) & 0xFF) as u8,
                }
            })
            .collect();
        let img = imgref::ImgVec::new(pixels, width, height);
        let config = crate::EncodeConfig::default();
        let encoded = crate::encode::encode_rgb8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB).unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();
        let decoded = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();
        let dec_img = decoded
            .pixels
            .as_view()
            .as_imgref::<Rgb<u8>>()
            .unwrap_or_else(|_| panic!("expected Rgb8, got {:?}", decoded.pixels.format()));
        assert_eq!(dec_img.width(), width);
        assert_eq!(dec_img.height(), height);
    }

    #[test]
    fn immediate_cancel_encode_returns_stopped() {
        use enough::{Stop, StopReason};

        /// A Stop that always says "stop now".
        struct AlreadyCancelled;
        impl Stop for AlreadyCancelled {
            fn check(&self) -> Result<(), StopReason> {
                Err(StopReason::Cancelled)
            }
        }

        let config = PngEncoderConfig::new();
        let stop =
            zencodec::how_far::SharedPulse::new(zencodec::how_far::StopOnly::new(AlreadyCancelled));
        let job = config.clone().job().with_pulse(stop);
        let encoder = job.encoder().unwrap();

        // Create a small 2x2 RGB8 image
        let pixels = vec![Rgb { r: 0u8, g: 0, b: 0 }; 4];
        let img = Img::new(pixels, 2, 2);
        let slice = crate::pixel::view_from_imgref(img.as_ref()).unwrap();

        use zencodec::encode::Encoder;
        let result = encoder.encode(slice);
        assert!(result.is_err());
        // Pattern B: `Encoder::encode` returns the `At<CodecError>` envelope, so
        // the cancellation surfaces as the `Cancelled` category (the faithful
        // equivalent of the old `PngError::Stopped(StopReason::Cancelled)`).
        use zencodec::errors::CategorizedError;
        let err = result.unwrap_err();
        assert_eq!(
            err.category(),
            zencodec::ErrorCategory::Stopped(enough::StopReason::Cancelled),
            "expected a cancellation error, got: {err}"
        );
    }

    #[test]
    fn zero_deadline_encode_still_succeeds() {
        // An immediately-expired deadline should still succeed by returning a fast result
        // (at least one strategy is always tried before checking the deadline)
        let config = crate::EncodeConfig::default();
        let deadline =
            almost_enough::time::WithTimeout::new(enough::Unstoppable, std::time::Duration::ZERO);
        let config = config.with_compression_deadline(deadline);

        let pixels = vec![
            rgb::Rgba {
                r: 255u8,
                g: 0,
                b: 0,
                a: 255,
            };
            16
        ];
        let img = imgref::ImgVec::new(pixels, 4, 4);
        let result = crate::encode::encode_rgba8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            None,
            &config,
            None,
        );
        assert!(result.is_ok(), "zero-deadline encode should still succeed");

        // Verify it decodes
        let encoded = result.unwrap();
        let decoded = crate::decode::decode(&encoded, &PngDecodeConfig::none(), None).unwrap();
        assert_eq!(decoded.info.width, 4);
        assert_eq!(decoded.info.height, 4);
    }

    #[test]
    fn immediate_cancel_decode_returns_stopped() {
        use enough::{Stop, StopReason};

        struct AlreadyCancelled;
        impl Stop for AlreadyCancelled {
            fn check(&self) -> Result<(), StopReason> {
                Err(StopReason::Cancelled)
            }
        }

        // First encode a valid PNG
        let pixels = vec![
            rgb::Rgba {
                r: 128u8,
                g: 64,
                b: 32,
                a: 255,
            };
            16
        ];
        let img = imgref::ImgVec::new(pixels, 4, 4);
        let config = crate::EncodeConfig::default();
        let encoded = crate::encode::encode_rgba8(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            None,
            &config,
            None,
        )
        .unwrap();

        // Now try to decode with immediate cancel
        let result = crate::decode::decode(
            &encoded,
            &PngDecodeConfig::none(),
            Some(&how_far::StopOnly::borrowed(&AlreadyCancelled)),
        );
        assert!(result.is_err());
        match result.unwrap_err().decompose().0 {
            PngError::Stopped(reason) => {
                assert_eq!(reason, StopReason::Cancelled);
            }
            other => panic!("expected PngError::Stopped, got: {other}"),
        }
    }

    #[test]
    fn quality_getter_setter() {
        // Default → no quality set, lossless
        let enc = PngEncoderConfig::new();
        assert_eq!(enc.generic_quality(), None);
        assert_eq!(enc.is_lossless(), Some(true));

        // quality 100.0 → still lossless
        let enc = PngEncoderConfig::new().with_generic_quality(100.0);
        assert_eq!(enc.generic_quality(), Some(100.0));
        assert_eq!(enc.is_lossless(), Some(true));

        // quality < 100.0 → lossy
        let enc = PngEncoderConfig::new().with_generic_quality(90.0);
        assert_eq!(enc.generic_quality(), Some(90.0));
        assert_eq!(enc.is_lossless(), Some(false));

        // quality 0.0 → lossy
        let enc = PngEncoderConfig::new().with_generic_quality(0.0);
        assert_eq!(enc.generic_quality(), Some(0.0));
        assert_eq!(enc.is_lossless(), Some(false));

        // effort + quality compose independently
        let enc = PngEncoderConfig::new()
            .with_generic_effort(5)
            .with_generic_quality(75.0);
        assert_eq!(enc.generic_effort(), Some(5));
        assert_eq!(enc.generic_quality(), Some(75.0));
        assert_eq!(enc.is_lossless(), Some(false));
    }

    #[test]
    fn quality_to_mpe_curve() {
        // Exact table points
        assert_eq!(quality_to_mpe(100.0), 0.0);
        assert_eq!(quality_to_mpe(99.0), 0.003);
        assert_eq!(quality_to_mpe(0.0), 0.100);

        // libjpeg-turbo SSIM2-calibrated points
        let mpe_95 = quality_to_mpe(95.0);
        assert!((mpe_95 - 0.007).abs() < 0.001, "q95 mpe={mpe_95}");

        let mpe_90 = quality_to_mpe(90.0);
        assert!((mpe_90 - 0.011).abs() < 0.001, "q90 mpe={mpe_90}");

        let mpe_75 = quality_to_mpe(75.0);
        assert!((mpe_75 - 0.026).abs() < 0.001, "q75 mpe={mpe_75}");

        let mpe_50 = quality_to_mpe(50.0);
        assert!((mpe_50 - 0.044).abs() < 0.001, "q50 mpe={mpe_50}");

        // Interpolated mid-point: q97 between q99 (0.003) and q95 (0.007)
        let mpe_97 = quality_to_mpe(97.0);
        assert!(mpe_97 > 0.003 && mpe_97 < 0.007, "q97 mpe={mpe_97}");

        // Monotonicity: lower quality → higher MPE (more tolerant)
        assert!(quality_to_mpe(90.0) > quality_to_mpe(99.0));
        assert!(quality_to_mpe(75.0) > quality_to_mpe(90.0));
        assert!(quality_to_mpe(50.0) > quality_to_mpe(75.0));
        assert!(quality_to_mpe(0.0) > quality_to_mpe(50.0));

        // Clamping: values outside 0-100 are clamped
        assert_eq!(quality_to_mpe(-10.0), quality_to_mpe(0.0));
        assert_eq!(quality_to_mpe(200.0), quality_to_mpe(100.0));
    }

    #[cfg(feature = "quantize")]
    #[test]
    fn quality_auto_indexed_rgba8() {
        // Create a simple image with few unique colors — should always quantize
        let pixels: Vec<Rgba<u8>> = vec![
            Rgba {
                r: 255,
                g: 0,
                b: 0,
                a: 255,
            },
            Rgba {
                r: 0,
                g: 255,
                b: 0,
                a: 255,
            },
            Rgba {
                r: 0,
                g: 0,
                b: 255,
                a: 255,
            },
            Rgba {
                r: 255,
                g: 255,
                b: 0,
                a: 255,
            },
        ];
        let img = imgref::ImgVec::new(pixels, 2, 2);

        // Lossless encode (no quality set)
        let enc_lossless = PngEncoderConfig::new();
        let out_lossless = enc_lossless
            .encode_rgba8(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                    .unwrap(),
            )
            .unwrap();

        // Lossy encode (quality 90 → auto-indexed)
        let enc_lossy = PngEncoderConfig::new().with_generic_quality(90.0);
        let out_lossy = enc_lossy
            .encode_rgba8(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                    .unwrap(),
            )
            .unwrap();

        // Both should produce valid PNG
        assert_eq!(
            &out_lossless.data()[..8],
            &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]
        );
        assert_eq!(
            &out_lossy.data()[..8],
            &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]
        );

        // With only 4 colors, auto-indexed should produce a PLTE chunk
        // (indexed PNG is smaller than truecolor for few-color images)
        let has_plte = out_lossy.data().windows(4).any(|w| w == b"PLTE");
        assert!(
            has_plte,
            "expected indexed PNG with PLTE chunk for 4-color image"
        );

        // Both should decode correctly
        let dec = PngDecoderConfig::new();
        let d_lossless = dec.clone().decode(out_lossless.data()).unwrap();
        let d_lossy = dec.decode(out_lossy.data()).unwrap();
        assert_eq!(d_lossless.width(), 2);
        assert_eq!(d_lossy.width(), 2);
    }

    // ── Builder methods ──

    #[test]
    fn with_compression_sets_config() {
        let enc = PngEncoderConfig::new().with_compression(crate::Compression::Turbo);
        let pixels = vec![Rgb::<u8> { r: 0, g: 0, b: 0 }; 4];
        let img = Img::new(pixels, 2, 2);
        let out = enc
            .encode_rgb8(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB)
                    .unwrap(),
            )
            .unwrap();
        assert!(!out.data().is_empty());
    }

    #[test]
    fn with_filter_sets_config() {
        let enc = PngEncoderConfig::new().with_filter(crate::Filter::Auto);
        let pixels = vec![Rgb::<u8> { r: 0, g: 0, b: 0 }; 4];
        let img = Img::new(pixels, 2, 2);
        let out = enc
            .encode_rgb8(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB)
                    .unwrap(),
            )
            .unwrap();
        assert!(!out.data().is_empty());
    }

    #[test]
    fn default_encoder_config() {
        let enc: PngEncoderConfig = Default::default();
        assert!(enc.generic_effort().is_none());
        assert!(enc.generic_quality().is_none());
    }

    // ── 16-bit encode convenience methods ──

    #[test]
    fn encode_rgb16_roundtrip() {
        let enc = PngEncoderConfig::new();
        let pixels = vec![
            Rgb {
                r: 1000u16,
                g: 2000,
                b: 3000
            };
            4
        ];
        let img = Img::new(pixels, 2, 2);
        let out = enc
            .encode_rgb16(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB)
                    .unwrap(),
            )
            .unwrap();
        assert!(!out.data().is_empty());
        assert_eq!(
            &out.data()[..8],
            &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]
        );
    }

    #[test]
    fn encode_rgba16_roundtrip() {
        let enc = PngEncoderConfig::new();
        let pixels = vec![
            Rgba {
                r: 1000u16,
                g: 2000,
                b: 3000,
                a: 65535
            };
            4
        ];
        let img = Img::new(pixels, 2, 2);
        let out = enc
            .encode_rgba16(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                    .unwrap(),
            )
            .unwrap();
        assert!(!out.data().is_empty());
    }

    #[test]
    fn encode_gray16_roundtrip() {
        let enc = PngEncoderConfig::new();
        let pixels = vec![Gray::new(30000u16); 4];
        let img = Img::new(pixels, 2, 2);
        let out = enc
            .encode_gray16(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::GRAY_SRGB)
                    .unwrap(),
            )
            .unwrap();
        assert!(!out.data().is_empty());
    }

    // ── effort_to_compression coverage ──

    #[test]
    fn effort_to_compression_all_levels() {
        use crate::Compression;
        // Cover all branches including the uncovered ones (2-8, 12+)
        assert!(matches!(effort_to_compression(-1), Compression::None));
        assert!(matches!(effort_to_compression(0), Compression::None));
        assert!(matches!(effort_to_compression(1), Compression::Fastest));
        assert!(matches!(effort_to_compression(2), Compression::Turbo));
        assert!(matches!(effort_to_compression(3), Compression::Fast));
        assert!(matches!(effort_to_compression(4), Compression::Balanced));
        assert!(matches!(effort_to_compression(5), Compression::Thorough));
        assert!(matches!(effort_to_compression(6), Compression::High));
        assert!(matches!(effort_to_compression(7), Compression::Aggressive));
        assert!(matches!(effort_to_compression(8), Compression::Intense));
        assert!(matches!(effort_to_compression(9), Compression::Crush));
        assert!(matches!(effort_to_compression(10), Compression::Maniac));
        assert!(matches!(effort_to_compression(11), Compression::Brag));
        assert!(matches!(effort_to_compression(12), Compression::Minutes));
        assert!(matches!(effort_to_compression(100), Compression::Minutes));
    }

    // ── quality_to_mpe coverage ──

    #[test]
    fn quality_to_mpe_endpoints() {
        // q=100 → mpe=0.0
        assert_eq!(quality_to_mpe(100.0), 0.0);
        // q=0 → mpe=0.1
        assert_eq!(quality_to_mpe(0.0), 0.1);
        // q > 100 → clamped to 100 → 0.0
        assert_eq!(quality_to_mpe(150.0), 0.0);
        // q < 0 → clamped to 0 → 0.1
        assert_eq!(quality_to_mpe(-10.0), 0.1);
    }

    #[test]
    fn quality_to_mpe_interpolation() {
        // q=95 should be 0.007
        assert!((quality_to_mpe(95.0) - 0.007).abs() < 0.0001);
        // q=50 should be 0.044
        assert!((quality_to_mpe(50.0) - 0.044).abs() < 0.0001);
        // Interpolated value between 95 and 99
        let mid = quality_to_mpe(97.0);
        assert!(mid > 0.003 && mid < 0.007);
    }

    // ── EncodeJob trait methods ──

    #[test]
    fn encode_job_with_stop() {
        let enc = PngEncoderConfig::new();
        let stop = zencodec::how_far::SharedPulse::new(zencodec::how_far::StopOnly::new(
            enough::Unstoppable,
        ));
        let job = enc.job().with_pulse(stop);
        let encoder = job.encoder().unwrap();
        let pixels = vec![Rgb { r: 0u8, g: 0, b: 0 }; 4];
        let img = Img::new(pixels, 2, 2);
        let out = encoder.do_encode(
            bytemuck::cast_slice(img.buf()),
            2,
            2,
            crate::encode::ColorType::Rgb,
        );
        assert!(out.is_ok());
    }

    #[test]
    fn encode_job_with_limits() {
        let enc = PngEncoderConfig::new();
        let limits = ResourceLimits::default();
        let job = enc.job().with_limits(limits);
        let encoder = job.encoder().unwrap();
        let pixels = vec![Rgb { r: 0u8, g: 0, b: 0 }; 4];
        let img = Img::new(pixels, 2, 2);
        let out = encoder.do_encode(
            bytemuck::cast_slice(img.buf()),
            2,
            2,
            crate::encode::ColorType::Rgb,
        );
        assert!(out.is_ok());
    }

    #[test]
    fn encode_job_with_metadata() {
        let enc = PngEncoderConfig::new();
        let meta = Metadata::default();
        let job = enc
            .job()
            .with_unfiltered_metadata(zenmeta::metadata::filter(
                &meta,
                &zencodec::MetadataPolicy::PreserveExact,
            ));
        let encoder = job.encoder().unwrap();
        let pixels = vec![Rgb { r: 0u8, g: 0, b: 0 }; 4];
        let img = Img::new(pixels, 2, 2);
        let out = encoder.do_encode(
            bytemuck::cast_slice(img.buf()),
            2,
            2,
            crate::encode::ColorType::Rgb,
        );
        assert!(out.is_ok());
    }

    #[test]
    fn encode_job_animation_frame_encoder() {
        let enc = PngEncoderConfig::new();
        let job = enc.job().with_canvas_size(8, 8).with_loop_count(Some(0));
        let frame_enc = job.animation_frame_encoder();
        assert!(frame_enc.is_ok());
    }

    /// End-to-end: a CICP-only Display P3 source synthesizes and embeds the
    /// bundled Display P3 ICC. PNG's `cICP` is not a sole-safe carrier, so the
    /// resolver keeps an ICC companion for viewers that ignore `cICP`. Exercises
    /// the `SynthesizeFrom` → `synthesize_icc_for_cicp` lowering (the transfer-aware
    /// switch) through a real encode + decode roundtrip.
    #[test]
    fn cicp_only_display_p3_synthesizes_icc() {
        let enc = PngEncoderConfig::new();
        let meta = Metadata::default().with_cicp(zenpixels::Cicp::DISPLAY_P3);
        let job = enc
            .job()
            .with_unfiltered_metadata(zenmeta::metadata::filter(
                &meta,
                &zencodec::MetadataPolicy::PreserveExact,
            ));
        let encoder = job.encoder().unwrap();
        let pixels = vec![
            Rgb {
                r: 10u8,
                g: 20,
                b: 30
            };
            4
        ];
        let img = Img::new(pixels, 2, 2);
        let out = encoder
            .do_encode(
                bytemuck::cast_slice(img.buf()),
                2,
                2,
                crate::encode::ColorType::Rgb,
            )
            .unwrap();

        let decoded = crate::decode::decode(out.data(), &PngDecodeConfig::none(), None).unwrap();
        let embedded = decoded
            .info
            .icc_profile
            .as_deref()
            .expect("CICP-only Display P3 must synthesize + embed an ICC");
        // What the profile describes, not its bytes: zenpixels 0.2.17
        // synthesizes the exact, cicp-tagged profile rather than the curated
        // `DISPLAY_P3_V4`, whose colorants are truncated (zenpixels#86/#87).
        let id =
            zenpixels::icc::IccIdentification::from_icc(embedded).expect("a recognised profile");
        let cicp = id.to_cicp().expect("CICP for the profile");
        assert_eq!(
            (cicp.color_primaries, cicp.transfer_characteristics),
            (12, 13),
            "embedded ICC must describe Display P3 with the sRGB curve"
        );
    }

    /// Both feature configurations ship the database used for the companion ICC.
    #[test]
    fn cicp_pq_embeds_a_bt2020_pq_rgb_profile() {
        let output = PngEncoderConfig::new()
            .with_downcast(crate::encode::DowncastFlags::none())
            .job()
            .try_with_metadata_policy(
                Metadata::none().with_cicp(Cicp::BT2100_PQ_RGB),
                zencodec::MetadataPolicy::PreserveExact,
            )
            .unwrap()
            .try_with_policy(
                zencodec::encode::EncodePolicy::none()
                    .with_color(zencodec::ColorEmitPolicy::Balanced),
            )
            .unwrap()
            .encoder()
            .unwrap()
            .do_encode(&[10, 20, 30], 1, 1, crate::encode::ColorType::Rgb)
            .unwrap();

        let cicp = crate::chunk::ChunkIter::new(output.data())
            .map(Result::unwrap)
            .find(|chunk| &chunk.chunk_type == b"cICP")
            .unwrap();
        assert_eq!(cicp.data, [9, 16, 0, 1]);

        let mut oracle = png::Decoder::new(std::io::Cursor::new(output.data()))
            .read_info()
            .unwrap();
        let mut samples = [0; 3];
        let frame = oracle.next_frame(&mut samples).unwrap();
        assert_eq!(frame.color_type, png::ColorType::Rgb);
        assert_eq!(samples, [10, 20, 30]);
        let icc = oracle.info().icc_profile.as_deref().unwrap();
        assert_eq!(&icc[12..24], b"mntrRGB XYZ ");
        assert_eq!(&icc[36..40], b"acsp");

        let read_u32 = |bytes: &[u8]| u32::from_be_bytes(bytes.try_into().unwrap());
        let table_end = 132 + 12 * read_u32(&icc[128..132]) as usize;
        let tag = |name: &[u8; 4]| {
            let entry = icc[132..table_end]
                .as_chunks::<12>()
                .0
                .iter()
                .find(|entry| &entry[..4] == name)
                .unwrap();
            let start = read_u32(&entry[4..8]) as usize;
            &icc[start..start + read_u32(&entry[8..12]) as usize]
        };
        // Linear BT.2020 RGB-to-XYZ with Bradford D65-to-D50 adaptation.
        for (name, expected) in [
            (b"rXYZ", [0.6735, 0.2790, -0.0019]),
            (b"gXYZ", [0.1657, 0.6753, 0.0300]),
            (b"bXYZ", [0.1250, 0.0456, 0.7969]),
        ] {
            let xyz = tag(name);
            assert_eq!(&xyz[..4], b"XYZ ");
            for (actual, expected) in xyz[8..20].as_chunks::<4>().0.iter().zip(expected) {
                let value = f64::from(i32::from_be_bytes(*actual)) / 65_536.0;
                assert!(
                    (value - expected).abs() <= 0.0002,
                    "{name:?}: {value} vs {expected}"
                );
            }
        }
        assert_eq!(&tag(b"cicp")[8..12], &[9, 16, 0, 1]);

        let curve = tag(b"rTRC");
        assert_eq!(tag(b"gTRC"), curve);
        assert_eq!(tag(b"bTRC"), curve);
        assert_eq!(&curve[..4], b"curv");
        let n = read_u32(&curve[8..12]) as usize;
        for i in [0, 1, n / 64, n / 16, n / 8, n / 4, n / 2, 3 * n / 4, n - 1] {
            // ST 2084 EOTF, normalized to 10,000 nits and rounded to ICC u16.
            let v = (i as f64 / (n - 1) as f64).powf(32.0 / 2523.0);
            let pq = ((v - 3424.0 / 4096.0).max(0.0) / (2413.0 / 128.0 - (2392.0 / 128.0) * v))
                .powf(16384.0 / 2610.0);
            let expected = (65535.0 * pq).round() as u16;
            let actual = u16::from_be_bytes(curve[12 + 2 * i..14 + 2 * i].try_into().unwrap());
            assert!(
                actual.abs_diff(expected) <= 1,
                "TRC[{i}]: {actual} vs {expected}"
            );
        }
        assert_eq!(&tag(b"A2B0")[..4], b"mAB ");
        assert_eq!(&tag(b"D2B0")[..4], b"mpet");
    }

    // ── EncoderConfig trait ──

    #[test]
    fn encoder_supported_descriptors() {
        let descs = <PngEncoderConfig as EncoderConfig>::supported_pixel_formats();
        assert!(!descs.is_empty());
        assert!(descs.contains(&zenpixels::formats::RGB8_SRGB));
        assert!(descs.contains(&zenpixels::formats::RGBA8_SRGB));
    }

    #[test]
    fn encoder_is_lossless() {
        let enc = PngEncoderConfig::new();
        assert_eq!(enc.is_lossless(), Some(true));
        let enc_lossy = enc.with_generic_quality(90.0);
        assert_eq!(enc_lossy.is_lossless(), Some(false));
    }

    // ── Encoder trait roundtrip tests ──

    #[test]
    fn encoder_trait_rgb8() {
        use zencodec::encode::Encoder;
        let pixels: Vec<Rgb<u8>> = (0..16 * 16)
            .map(|i| Rgb {
                r: (i % 256) as u8,
                g: ((i * 3) % 256) as u8,
                b: ((i * 7) % 256) as u8,
            })
            .collect();
        let img = imgref::ImgVec::new(pixels, 16, 16);
        let config = PngEncoderConfig::new();
        let encoder = config.clone().job().encoder().unwrap();
        let output = encoder
            .encode(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();
        assert!(!output.is_empty());
        assert_eq!(output.format(), ImageFormat::Png);
    }

    #[test]
    fn encoder_trait_rgba8() {
        use zencodec::encode::Encoder;
        let pixels: Vec<Rgba<u8>> = (0..16 * 16)
            .map(|i| Rgba {
                r: (i % 256) as u8,
                g: ((i * 3) % 256) as u8,
                b: ((i * 7) % 256) as u8,
                a: 255,
            })
            .collect();
        let img = imgref::ImgVec::new(pixels, 16, 16);
        let config = PngEncoderConfig::new();
        let encoder = config.clone().job().encoder().unwrap();
        let output = encoder
            .encode(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();
        assert!(!output.is_empty());
        assert_eq!(output.format(), ImageFormat::Png);
    }

    #[test]
    fn encoder_trait_gray8() {
        use zencodec::encode::Encoder;
        let pixels: Vec<Gray<u8>> = (0..16 * 16).map(|i| Gray((i % 256) as u8)).collect();
        let img = imgref::ImgVec::new(pixels, 16, 16);
        let config = PngEncoderConfig::new();
        let encoder = config.clone().job().encoder().unwrap();
        let output = encoder
            .encode(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();
        assert!(!output.is_empty());
        assert_eq!(output.format(), ImageFormat::Png);
    }

    #[test]
    fn encoder_trait_rgb16() {
        use zencodec::encode::Encoder;
        let pixels: Vec<Rgb<u16>> = (0..16 * 16)
            .map(|i| Rgb {
                r: (i * 256) as u16,
                g: ((i * 3 * 256) % 65536) as u16,
                b: 0,
            })
            .collect();
        let img = imgref::ImgVec::new(pixels, 16, 16);
        let config = PngEncoderConfig::new();
        let encoder = config.clone().job().encoder().unwrap();
        let output = encoder
            .encode(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();
        assert!(!output.is_empty());
        assert_eq!(output.format(), ImageFormat::Png);
    }

    #[test]
    fn encoder_trait_rgba16() {
        use zencodec::encode::Encoder;
        let pixels: Vec<Rgba<u16>> = (0..16 * 16)
            .map(|i| Rgba {
                r: (i * 256) as u16,
                g: ((i * 3 * 256) % 65536) as u16,
                b: 0,
                a: 65535,
            })
            .collect();
        let img = imgref::ImgVec::new(pixels, 16, 16);
        let config = PngEncoderConfig::new();
        let encoder = config.clone().job().encoder().unwrap();
        let output = encoder
            .encode(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();
        assert!(!output.is_empty());
        assert_eq!(output.format(), ImageFormat::Png);
    }

    #[test]
    fn encoder_trait_gray16() {
        use zencodec::encode::Encoder;
        let pixels: Vec<Gray<u16>> = (0..16 * 16).map(|i| Gray((i * 256) as u16)).collect();
        let img = imgref::ImgVec::new(pixels, 16, 16);
        let config = PngEncoderConfig::new();
        let encoder = config.clone().job().encoder().unwrap();
        let output = encoder
            .encode(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();
        assert!(!output.is_empty());
        assert_eq!(output.format(), ImageFormat::Png);
    }

    #[test]
    fn encoder_trait_rgb_f32() {
        use zencodec::encode::Encoder;
        let pixels: Vec<Rgb<f32>> = (0..16 * 16)
            .map(|i| Rgb {
                r: (i % 256) as f32 / 255.0,
                g: ((i * 3) % 256) as f32 / 255.0,
                b: ((i * 7) % 256) as f32 / 255.0,
            })
            .collect();
        let img = imgref::ImgVec::new(pixels, 16, 16);
        let config = PngEncoderConfig::new();
        let encoder = config.clone().job().encoder().unwrap();
        let output = encoder
            .encode(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();
        assert!(!output.is_empty());
        assert_eq!(output.format(), ImageFormat::Png);
    }

    #[test]
    fn encoder_trait_rgba_f32() {
        use zencodec::encode::Encoder;
        let pixels: Vec<Rgba<f32>> = (0..16 * 16)
            .map(|i| Rgba {
                r: (i % 256) as f32 / 255.0,
                g: ((i * 3) % 256) as f32 / 255.0,
                b: ((i * 7) % 256) as f32 / 255.0,
                a: 1.0,
            })
            .collect();
        let img = imgref::ImgVec::new(pixels, 16, 16);
        let config = PngEncoderConfig::new();
        let encoder = config.clone().job().encoder().unwrap();
        let output = encoder
            .encode(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();
        assert!(!output.is_empty());
        assert_eq!(output.format(), ImageFormat::Png);
    }

    #[test]
    fn encoder_trait_gray_f32() {
        use zencodec::encode::Encoder;
        let pixels: Vec<Gray<f32>> = (0..16 * 16)
            .map(|i| Gray((i % 256) as f32 / 255.0))
            .collect();
        let img = imgref::ImgVec::new(pixels, 16, 16);
        let config = PngEncoderConfig::new();
        let encoder = config.clone().job().encoder().unwrap();
        let output = encoder
            .encode(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();
        assert!(!output.is_empty());
        assert_eq!(output.format(), ImageFormat::Png);
    }

    #[test]
    fn encoder_trait_bgra8() {
        use zencodec::encode::Encoder;
        let pixels: Vec<rgb::alt::BGRA<u8>> = (0..16 * 16)
            .map(|i| rgb::alt::BGRA {
                b: (i % 256) as u8,
                g: 128,
                r: 64,
                a: 255,
            })
            .collect();
        let img = imgref::ImgVec::new(pixels, 16, 16);
        let config = PngEncoderConfig::new();
        let encoder = config.clone().job().encoder().unwrap();
        let output = encoder
            .encode(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();
        assert!(!output.is_empty());
        assert_eq!(output.format(), ImageFormat::Png);
    }

    // ── ResourceLimits enforcement tests ──

    #[test]
    fn encode_max_output_bytes_rejects_large_output() {
        use zencodec::encode::Encoder;
        // Encode a 32x32 RGB image — output will be well over 100 bytes.
        let pixels: Vec<Rgb<u8>> = (0..32 * 32)
            .map(|i| Rgb {
                r: (i % 256) as u8,
                g: ((i * 3) % 256) as u8,
                b: ((i * 7) % 256) as u8,
            })
            .collect();
        let img = imgref::ImgVec::new(pixels, 32, 32);
        let config = PngEncoderConfig::new();
        let limits = ResourceLimits::none().with_max_output(100);
        let encoder = config.clone().job().with_limits(limits).encoder().unwrap();
        let result = encoder.encode(crate::pixel::view_from_imgref(img.as_ref()).unwrap());
        let err = result.unwrap_err();
        let msg = alloc::format!("{}", err);
        assert!(
            msg.contains("limit exceeded") || msg.contains("output size"),
            "expected limit exceeded error, got: {msg}"
        );
    }

    #[test]
    fn encode_max_output_bytes_allows_small_output() {
        use zencodec::encode::Encoder;
        // 2x2 tiny image — output will be small but still a valid PNG
        let pixels: Vec<Rgb<u8>> = vec![Rgb { r: 0, g: 0, b: 0 }; 4];
        let img = imgref::ImgVec::new(pixels, 2, 2);
        let config = PngEncoderConfig::new();
        // Allow up to 10 KB — should be plenty for a 2x2 PNG
        let limits = ResourceLimits::none().with_max_output(10_000);
        let encoder = config.clone().job().with_limits(limits).encoder().unwrap();
        let result = encoder.encode(crate::pixel::view_from_imgref(img.as_ref()).unwrap());
        assert!(result.is_ok(), "expected success, got: {:?}", result.err());
    }

    #[test]
    fn apng_push_frame_rejects_over_max_frames() {
        use zencodec::encode::AnimationFrameEncoder;
        let config = PngEncoderConfig::new();
        let limits = ResourceLimits::none().with_max_frames(2);
        let job = config
            .job()
            .with_canvas_size(4, 4)
            .with_loop_count(Some(0))
            .with_limits(limits);
        let mut enc = job.animation_frame_encoder().unwrap();

        let make_frame = || {
            let pixels: Vec<Rgba<u8>> = vec![
                Rgba {
                    r: 0,
                    g: 0,
                    b: 0,
                    a: 255,
                };
                16
            ];
            imgref::ImgVec::new(pixels, 4, 4)
        };

        // First two frames should succeed
        let img1 = make_frame();
        enc.push_frame(
            crate::pixel::view_from_imgref(img1.as_ref()).unwrap(),
            zencodec::animation::FrameDuration::from_millis(100),
            None,
        )
        .unwrap();
        let img2 = make_frame();
        enc.push_frame(
            crate::pixel::view_from_imgref(img2.as_ref()).unwrap(),
            zencodec::animation::FrameDuration::from_millis(100),
            None,
        )
        .unwrap();

        // Third frame should fail with limit exceeded
        let img3 = make_frame();
        let result = enc.push_frame(
            crate::pixel::view_from_imgref(img3.as_ref()).unwrap(),
            zencodec::animation::FrameDuration::from_millis(100),
            None,
        );
        let err = result.unwrap_err();
        let msg = alloc::format!("{}", err);
        assert!(
            msg.contains("limit exceeded") || msg.contains("frame count"),
            "expected frame limit error, got: {msg}"
        );
    }

    #[test]
    fn issue_80_apng_cumulative_limits_model_a_probes_and_policies() {
        use zencodec::decode::{AnimationFrameDecoder as _, Decode as _, DecodeJob as _};
        use zencodec::encode::{AnimationFrameEncoder as _, EncodeJob as _, Encoder as _};
        use zencodec::errors::{LimitKind, ResourceError};
        use zencodec::{CodecErrorExt as _, ErrorCategory};

        let make_frame = |v: u8| {
            let pixels: Vec<Rgba<u8>> = vec![
                Rgba {
                    r: v,
                    g: v.wrapping_add(10),
                    b: v.wrapping_add(20),
                    a: 255,
                };
                32 * 24
            ];
            imgref::ImgVec::new(pixels, 32, 24)
        };
        let dur_100ms = zencodec::animation::FrameDuration::from_millis(100);

        // Build a 3-frame 32x24 APNG (2,304 total pixels, 300 ms total).
        let encode_3frame = |limits: ResourceLimits, streaming: bool| {
            let cfg = if streaming {
                PngEncoderConfig::new().with_generic_effort(1)
            } else {
                PngEncoderConfig::new()
            };
            let mut enc = cfg
                .job()
                .with_canvas_size(32, 24)
                .with_loop_count(Some(0))
                .with_limits(limits)
                .animation_frame_encoder()?;
            if streaming {
                enc.begin(32, 24, PixelFormat::RGBA8_SRGB, Some(3))?;
            }
            for i in 0..3u8 {
                let frame = make_frame(i * 40);
                enc.push_frame(
                    crate::pixel::view_from_imgref(frame.as_ref()).unwrap(),
                    dur_100ms,
                    None,
                )?;
            }
            enc.finish(None)
        };

        let apng = encode_3frame(ResourceLimits::none(), false)
            .expect("3-frame APNG encode baseline")
            .into_vec();

        // 1. APNG encode enforces max_total_pixels and max_animation_ms (buffered + streamed).
        for streaming in [false, true] {
            let err_px = encode_3frame(
                ResourceLimits::none().with_max_total_pixels(1536),
                streaming,
            )
            .expect_err("APNG encode must reject max_total_pixels=1536");
            assert_eq!(
                err_px.error().category(),
                ErrorCategory::Resource(ResourceError::Limits(LimitKind::TotalPixels)),
            );
            assert_eq!(
                err_px.limit_exceeded().map(|l| l.kind()),
                Some(LimitKind::TotalPixels),
            );

            let err_dur =
                encode_3frame(ResourceLimits::none().with_max_animation_ms(250), streaming)
                    .expect_err("APNG encode must reject max_animation_ms=250");
            assert_eq!(
                err_dur.error().category(),
                ErrorCategory::Resource(ResourceError::Limits(LimitKind::Duration)),
            );
            assert_eq!(
                err_dur.limit_exceeded().map(|l| l.kind()),
                Some(LimitKind::Duration),
            );

            // Exact boundaries succeed.
            encode_3frame(
                ResourceLimits::none()
                    .with_max_total_pixels(2304)
                    .with_max_animation_ms(300)
                    .with_max_frames(3),
                streaming,
            )
            .expect("APNG encode exact boundary must succeed");
        }

        // 2. APNG decode enforces max_total_pixels and max_animation_ms with typed LimitExceeded.
        let decode_all = |limits: ResourceLimits| {
            let mut dec = PngDecoderConfig::new()
                .job()
                .with_limits(limits)
                .animation_frame_decoder(Cow::Borrowed(&apng), &[])?;
            let mut count = 0u32;
            while dec.render_next_frame(None)?.is_some() {
                count += 1;
            }
            Ok::<u32, At<CodecError>>(count)
        };
        let err_dec_px = decode_all(ResourceLimits::none().with_max_total_pixels(1536))
            .expect_err("APNG decode must reject max_total_pixels=1536");
        assert_eq!(
            err_dec_px.error().category(),
            ErrorCategory::Resource(ResourceError::Limits(LimitKind::TotalPixels)),
        );
        assert_eq!(
            err_dec_px.limit_exceeded().map(|l| l.kind()),
            Some(LimitKind::TotalPixels),
        );

        let err_dec_dur = decode_all(ResourceLimits::none().with_max_animation_ms(250))
            .expect_err("APNG decode must reject max_animation_ms=250");
        assert_eq!(
            err_dec_dur.error().category(),
            ErrorCategory::Resource(ResourceError::Limits(LimitKind::Duration)),
        );
        assert_eq!(
            err_dec_dur.limit_exceeded().map(|l| l.kind()),
            Some(LimitKind::Duration),
        );
        assert_eq!(
            decode_all(
                ResourceLimits::none()
                    .with_max_total_pixels(2304)
                    .with_max_animation_ms(300)
                    .with_max_frames(3),
            )
            .expect("APNG decode exact boundary"),
            3
        );

        // 3. Model A probes: fail on Stop, max_input_bytes, actual probe RAM,
        //    and probe_full max_frames; succeed on declared decode geometry.
        struct PreCancelled;
        impl enough::Stop for PreCancelled {
            fn check(&self) -> Result<(), enough::StopReason> {
                Err(enough::StopReason::Cancelled)
            }
        }
        let cancelled = zencodec::SharedPulse::new(how_far::StopOnly::new(PreCancelled));
        let stop_err = PngDecoderConfig::new()
            .job()
            .with_pulse(cancelled.clone())
            .probe(&apng)
            .expect_err("pre-cancelled probe must fail");
        assert_eq!(
            stop_err.error().category(),
            ErrorCategory::Stopped(enough::StopReason::Cancelled),
        );
        let stop_full_err = PngDecoderConfig::new()
            .job()
            .with_pulse(cancelled)
            .probe_full(&apng)
            .expect_err("pre-cancelled probe_full must fail");
        assert_eq!(
            stop_full_err.error().category(),
            ErrorCategory::Stopped(enough::StopReason::Cancelled),
        );

        let input_err = PngDecoderConfig::new()
            .job()
            .with_limits(ResourceLimits::none().with_max_input_bytes(apng.len() as u64 - 1))
            .probe(&apng)
            .expect_err("probe must enforce max_input_bytes");
        assert_eq!(
            input_err.error().category(),
            ErrorCategory::Resource(ResourceError::Limits(LimitKind::InputSize)),
        );
        assert_eq!(
            input_err.limit_exceeded().map(|l| l.kind()),
            Some(LimitKind::InputSize),
        );

        // Discovery-first: declared dimensions/pixels/total/duration and
        // decode-buffer max_memory on metadata-free APNG still probe cleanly.
        let tight_decode_limits = ResourceLimits::none()
            .with_max_width(8)
            .with_max_height(8)
            .with_max_pixels(16)
            .with_max_total_pixels(16)
            .with_max_animation_ms(50)
            .with_max_memory(1)
            .with_max_frames(2);
        let discovered = PngDecoderConfig::new()
            .job()
            .with_limits(tight_decode_limits)
            .probe(&apng)
            .expect("Model A probe must succeed over decode geometry/raster limits");
        assert_eq!((discovered.width, discovered.height), (32, 24));

        // probe_full enforces max_frames as a scan-work bound.
        let full_frames_err = PngDecoderConfig::new()
            .job()
            .with_limits(ResourceLimits::none().with_max_frames(2))
            .probe_full(&apng)
            .expect_err("probe_full must enforce max_frames");
        assert_eq!(
            full_frames_err.error().category(),
            ErrorCategory::Resource(ResourceError::Limits(LimitKind::Frames)),
        );
        assert_eq!(
            full_frames_err.limit_exceeded().map(|l| l.kind()),
            Some(LimitKind::Frames),
        );

        // Actual probe-time ancillary memory cap rejects iCCP allocation,
        // and allow_icc=false skips iCCP decompression so the same probe succeeds.
        let p3_icc = zenpixels_convert::icc_profiles::DISPLAY_P3_V4;
        let p3_spec = PixelFormat::new(
            zenpixels::SampleLayout::RGBA8,
            zenpixels::ColorSpace::icc(
                alloc::sync::Arc::from(p3_icc),
                3,
                AlphaMode::Straight,
                zenpixels::RenderingIntent::default(),
            ),
        )
        .unwrap();
        let p3_bytes = [10u8, 20, 30, 255];
        let p3_view = PixelView::from_bytes(&p3_bytes, 1, 1, &p3_spec).unwrap();
        let p3_png = PngEncoderConfig::new()
            .job()
            .encoder()
            .unwrap()
            .encode(p3_view.clone())
            .unwrap()
            .into_vec();

        let icc_mem_err = PngDecoderConfig::new()
            .job()
            .with_limits(ResourceLimits::none().with_max_memory(64))
            .probe(&p3_png)
            .expect_err("probe must reject iCCP exceeding probe memory cap");
        assert_eq!(
            icc_mem_err.error().category(),
            ErrorCategory::Resource(ResourceError::Limits(LimitKind::Memory)),
        );
        let icc_skipped = PngDecoderConfig::new()
            .job()
            .with_limits(ResourceLimits::none().with_max_memory(64))
            .try_with_policy(zencodec::decode::DecodePolicy::none().with_allow_icc(false))
            .unwrap()
            .probe(&p3_png)
            .expect("allow_icc=false must skip iCCP allocation during probe");
        assert!(icc_skipped.source_color.icc_profile.is_none());

        // 4. Direct attached Display P3 ICC under checked DISCARD_ALL fails closed.
        let discard =
            zencodec::MetadataPolicy::Custom(zencodec::advanced::MetadataFields::DISCARD_ALL);
        let discard_job = PngEncoderConfig::new()
            .job()
            .try_with_metadata_policy(Metadata::none(), discard)
            .unwrap();
        let discard_err = discard_job
            .encoder()
            .unwrap()
            .encode(p3_view)
            .expect_err("attached P3 ICC under checked DISCARD_ALL must fail closed");
        assert_eq!(
            discard_err.unsupported_operation(),
            Some(&zencodec::UnsupportedOperation::MetadataRetention),
        );

        // 5. strict=true rejects trailing garbage after IEND (decode + probe).
        let mut with_trailing = p3_png.clone();
        with_trailing.extend_from_slice(b"trailing garbage after IEND");
        let strict_policy = zencodec::decode::DecodePolicy::none().with_strict(true);
        assert!(
            PngDecoderConfig::new()
                .job()
                .try_with_policy(strict_policy)
                .unwrap()
                .probe(&with_trailing)
                .is_err(),
            "strict probe must reject trailing bytes after IEND"
        );
        assert!(
            PngDecoderConfig::new()
                .job()
                .try_with_policy(strict_policy)
                .unwrap()
                .decoder(Cow::Borrowed(&with_trailing), &[])
                .and_then(|d| d.decode())
                .is_err(),
            "strict decode must reject trailing bytes after IEND"
        );
        assert!(
            PngDecoderConfig::new()
                .job()
                .decoder(Cow::Borrowed(&with_trailing), &[])
                .and_then(|d| d.decode())
                .is_ok(),
            "default policy continues to tolerate trailing bytes after IEND"
        );
    }

    #[test]
    fn apng_push_frame_rejects_over_max_memory() {
        use zencodec::encode::AnimationFrameEncoder;
        let config = PngEncoderConfig::new();
        // 4x4 RGBA8 = 64 bytes per frame. Limit to 100 bytes total.
        let limits = ResourceLimits::none().with_max_memory(100);
        let job = config
            .job()
            .with_canvas_size(4, 4)
            .with_loop_count(Some(0))
            .with_limits(limits);
        let mut enc = job.animation_frame_encoder().unwrap();

        let make_frame = || {
            let pixels: Vec<Rgba<u8>> = vec![
                Rgba {
                    r: 0,
                    g: 0,
                    b: 0,
                    a: 255,
                };
                16
            ];
            imgref::ImgVec::new(pixels, 4, 4)
        };

        // First frame is 64 bytes — should succeed (64 <= 100)
        let img1 = make_frame();
        enc.push_frame(
            crate::pixel::view_from_imgref(img1.as_ref()).unwrap(),
            zencodec::animation::FrameDuration::from_millis(100),
            None,
        )
        .unwrap();

        // Second frame would be 128 bytes cumulative — should fail (128 > 100)
        let img2 = make_frame();
        let result = enc.push_frame(
            crate::pixel::view_from_imgref(img2.as_ref()).unwrap(),
            zencodec::animation::FrameDuration::from_millis(100),
            None,
        );
        let err = result.unwrap_err();
        let msg = alloc::format!("{}", err);
        assert!(
            msg.contains("limit exceeded") || msg.contains("memory"),
            "expected memory limit error, got: {msg}"
        );
    }

    /// The encode memory pre-flight gates on the CALIBRATED peak estimate
    /// (`heuristics::estimate_encode`), not the raw `w*h*bpp` input buffer.
    /// 512×512 RGB8 at the default effort (Balanced = e13): the input buffer
    /// is 768 KiB — the old input-buffer check ADMITTED it under a 4 MiB cap —
    /// but the measured encode peak is ~28 MiB (2026-06-23 VmHWM sweep; model
    /// typ ≈ 36 MiB), which would blow straight through the budget. The honest
    /// check must reject up front with `LimitExceeded::Memory`.
    #[test]
    fn encode_memory_preflight_rejects_calibrated_peak_over_budget() {
        let cap: u64 = 4 * 1024 * 1024;
        let (w, h) = (512u32, 512u32);
        let input_bytes = w as u64 * h as u64 * 3;
        assert!(
            input_bytes < cap,
            "input buffer must fit the cap (the old check admitted this size)"
        );
        let est =
            crate::heuristics::estimate_encode(w, h, 3, crate::Compression::default().effort())
                .unwrap()
                .peak_memory_bytes;
        assert!(
            est > cap,
            "calibrated peak must exceed the cap for this test"
        );

        let limits = ResourceLimits::none().with_max_memory(cap);
        let encoder = PngEncoderConfig::new()
            .job()
            .with_limits(limits)
            .encoder()
            .unwrap();
        let bytes = vec![128u8; (w * h * 3) as usize];
        let err = encoder
            .do_encode(&bytes, w, h, crate::encode::ColorType::Rgb)
            .unwrap_err();
        match err.error() {
            PngError::LimitExceeded(zencodec::LimitExceeded::Memory { actual, max }) => {
                assert_eq!(*max, cap);
                assert_eq!(
                    *actual, est,
                    "rejection must carry the calibrated peak estimate"
                );
            }
            other => panic!("expected LimitExceeded::Memory, got: {other:?}"),
        }
    }

    /// A budget that covers the calibrated peak admits the encode and it
    /// completes (moderate 64 MiB cap ≥ the ~36 MiB modeled peak for
    /// 512×512 RGB8 at the default effort).
    #[test]
    fn encode_memory_preflight_admits_within_budget() {
        use zencodec::encode::Encoder as _;
        let (w, h) = (512usize, 512usize);
        let cap: u64 = 64 * 1024 * 1024;
        let est = crate::heuristics::estimate_encode(
            w as u32,
            h as u32,
            3,
            crate::Compression::default().effort(),
        )
        .unwrap()
        .peak_memory_bytes;
        assert!(
            est <= cap,
            "modeled peak {est} must fit the moderate cap {cap}"
        );

        let limits = ResourceLimits::none().with_max_memory(cap);
        let pixels: Vec<Rgb<u8>> = (0..w * h)
            .map(|i| Rgb {
                r: (i % 251) as u8,
                g: (i / 7 % 253) as u8,
                b: (i / 13 % 255) as u8,
            })
            .collect();
        let img = imgref::ImgVec::new(pixels, w, h);
        let out = PngEncoderConfig::new()
            .job()
            .with_limits(limits)
            .encoder()
            .unwrap()
            .encode(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();
        assert!(!out.data().is_empty());
    }

    #[test]
    fn decode_max_input_bytes_rejects_large_input() {
        use zencodec::decode::{Decode, DecodeJob, DecoderConfig};
        // First, encode a valid PNG
        let pixels: Vec<Rgb<u8>> = vec![
            Rgb {
                r: 128,
                g: 64,
                b: 32
            };
            64
        ];
        let img = imgref::ImgVec::new(pixels, 8, 8);
        let enc = PngEncoderConfig::new();
        let encoded = enc
            .encode_rgb8(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB)
                    .unwrap(),
            )
            .unwrap();
        let data = encoded.data();

        // Now try to decode with a very small max_input_bytes limit
        let dec = PngDecoderConfig::new();
        let limits = ResourceLimits::none().with_max_input_bytes(10);
        let result = dec
            .job()
            .with_limits(limits)
            .decoder(Cow::Borrowed(data), &[])
            .unwrap()
            .decode();
        let err = result.unwrap_err();
        let msg = alloc::format!("{}", err);
        assert!(
            msg.contains("limit exceeded") || msg.contains("input size"),
            "expected input size limit error, got: {msg}"
        );
    }

    #[test]
    fn decode_max_input_bytes_allows_small_input() {
        use zencodec::decode::{Decode, DecodeJob, DecoderConfig};
        // Encode a tiny PNG
        let pixels: Vec<Rgb<u8>> = vec![Rgb { r: 0, g: 0, b: 0 }; 4];
        let img = imgref::ImgVec::new(pixels, 2, 2);
        let enc = PngEncoderConfig::new();
        let encoded = enc
            .encode_rgb8(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB)
                    .unwrap(),
            )
            .unwrap();
        let data = encoded.data();

        // Generous limit — should succeed
        let dec = PngDecoderConfig::new();
        let limits = ResourceLimits::none().with_max_input_bytes(100_000);
        let result = dec
            .job()
            .with_limits(limits)
            .decoder(Cow::Borrowed(data), &[])
            .unwrap()
            .decode();
        assert!(result.is_ok(), "expected success, got: {:?}", result.err());
    }

    // ── ThreadingPolicy tests ──

    #[test]
    fn encode_threading_policy_and_job_limits_preserve_worker_cap() {
        use zencodec::ThreadingPolicy;
        use zencodec::encode::{EncodeJob, EncoderConfig};

        let config = PngEncoderConfig::new()
            .with_threading(ThreadingPolicy::Sequential)
            .with_max_threads(4);
        assert!(!config.config.parallel);
        assert_eq!(config.config.max_threads, 4);

        // A later Parallel choice re-enables workers without losing the cap.
        let config = config.with_threading(ThreadingPolicy::Parallel);
        assert!(config.config.parallel);
        assert_eq!(config.config.max_threads, 4);
        let parallel = config
            .clone()
            .job()
            .with_limits(ResourceLimits::none().with_threading(ThreadingPolicy::Parallel))
            .encoder()
            .unwrap()
            .config_with_threading();
        assert!(parallel.parallel);
        assert_eq!(parallel.max_threads, 4);

        // A job's sequential limit wins over the configured policy and cap.
        let sequential = config
            .job()
            .with_limits(ResourceLimits::none().with_threading(ThreadingPolicy::Sequential))
            .encoder()
            .unwrap()
            .config_with_threading();
        assert!(!sequential.parallel);
        assert_eq!(sequential.max_threads, 1);
    }

    #[test]
    fn encode_parallel_job_does_not_override_sequential_config_or_one_thread_cap() {
        use zencodec::ThreadingPolicy;
        use zencodec::encode::{EncodeJob, EncoderConfig};

        for config in [
            PngEncoderConfig::new().with_threading(ThreadingPolicy::Sequential),
            PngEncoderConfig::new()
                .with_threading(ThreadingPolicy::Parallel)
                .with_max_threads(1),
        ] {
            let effective = config
                .job()
                .with_limits(ResourceLimits::none().with_threading(ThreadingPolicy::Parallel))
                .encoder()
                .unwrap()
                .config_with_threading();
            assert!(
                !effective
                    .compress_options(&enough::Unstoppable, &enough::Unstoppable, None)
                    .parallel
            );
        }
    }

    #[test]
    fn encode_single_thread_produces_valid_png() {
        use zencodec::ThreadingPolicy;
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

        let pixels: Vec<Rgb<u8>> = (0..32 * 32)
            .map(|i| Rgb {
                r: (i % 256) as u8,
                g: ((i * 3) % 256) as u8,
                b: ((i * 7) % 256) as u8,
            })
            .collect();
        let img = imgref::ImgVec::new(pixels, 32, 32);

        let config = PngEncoderConfig::new();
        let limits = ResourceLimits::none().with_threading(ThreadingPolicy::Sequential);
        let encoder = config.clone().job().with_limits(limits).encoder().unwrap();
        let output = encoder
            .encode(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();

        // Valid PNG header
        assert_eq!(
            &output.data()[0..8],
            &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]
        );

        // Roundtrip: decode it back
        use zencodec::decode::{Decode, DecodeJob, DecoderConfig};
        let dec = PngDecoderConfig::new();
        let result = dec
            .job()
            .decoder(Cow::Borrowed(output.data()), &[])
            .unwrap()
            .decode();
        assert!(
            result.is_ok(),
            "roundtrip decode failed: {:?}",
            result.err()
        );
    }

    #[test]
    fn encode_single_thread_matches_default_threading() {
        use zencodec::ThreadingPolicy;
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

        let pixels: Vec<Rgb<u8>> = vec![
            Rgb {
                r: 100,
                g: 150,
                b: 200,
            };
            16 * 16
        ];
        let img = imgref::ImgVec::new(pixels, 16, 16);

        // Encode with SingleThread
        let config_st = PngEncoderConfig::new();
        let limits = ResourceLimits::none().with_threading(ThreadingPolicy::Sequential);
        let st_output = config_st
            .job()
            .with_limits(limits)
            .encoder()
            .unwrap()
            .encode(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();

        // Encode with default (Unlimited)
        let config_def = PngEncoderConfig::new();
        let def_output = config_def
            .job()
            .encoder()
            .unwrap()
            .encode(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();

        // Both must be valid PNGs (same content, so should be identical)
        assert_eq!(
            &st_output.data()[0..8],
            &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]
        );
        assert_eq!(st_output.data().len(), def_output.data().len());
    }

    // TODO: fix lifetime issue — `config` must outlive `dyn_enc`
    // #[test]
    // fn encoder_trait_dyn_encoder() {
    //     let pixels: Vec<Rgb<u8>> = vec![
    //         Rgb {
    //             r: 100,
    //             g: 150,
    //             b: 200,
    //         };
    //         32 * 32
    //     ];
    //     let img = imgref::ImgVec::new(pixels, 32, 32);
    //     let config = PngEncoderConfig::new();
    //     let dyn_enc = config.clone().job().dyn_encoder().unwrap();
    //     let output = dyn_enc
    //         .encode(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
    //         .unwrap();
    //     assert!(!output.is_empty());
    //     assert_eq!(output.format(), ImageFormat::Png);
    // }

    // ── push_rows / finish tests ──

    #[test]
    fn push_rows_rgb8_roundtrip() {
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

        let w = 4u32;
        let h = 6u32;
        let pixels: Vec<Rgb<u8>> = (0..w * h)
            .map(|i| Rgb {
                r: (i * 7) as u8,
                g: (i * 13) as u8,
                b: (i * 19) as u8,
            })
            .collect();
        let img = Img::new(pixels.clone(), w as usize, h as usize);

        // Encode via push_rows (2 rows at a time)
        use zencodec::encode::{EncodeDeclaration, RowEncoder};
        let config = PngEncoderConfig::new();
        let mut encoder = config
            .clone()
            .job()
            .row_encoder(&EncodeDeclaration::new(w, h, PixelFormat::RGB8_SRGB))
            .unwrap();
        for strip_y in (0..h).step_by(2) {
            let strip = img.sub_image(0, strip_y as usize, w as usize, 2);
            let slice = crate::pixel::view_from_imgref(strip).unwrap();
            encoder.push_rows(slice).unwrap();
        }
        let push_output = encoder.finish().unwrap();

        // Encode via one-shot for comparison
        let oneshot_output = config
            .job()
            .encoder()
            .unwrap()
            .encode(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();

        // Both should produce valid PNG of the same dimensions
        assert!(!push_output.data().is_empty());
        let decoded_push =
            crate::decode(push_output.data(), &crate::PngDecodeConfig::strict(), None).unwrap();
        let decoded_one = crate::decode(
            oneshot_output.data(),
            &crate::PngDecodeConfig::strict(),
            None,
        )
        .unwrap();
        assert_eq!(decoded_push.info.width, w);
        assert_eq!(decoded_push.info.height, h);
        // Pixel data should be identical
        assert_eq!(
            decoded_push
                .pixels
                .as_view()
                .to_contiguous_bytes()
                .expect("native PNG buffer")
                .into_owned(),
            decoded_one
                .pixels
                .as_view()
                .to_contiguous_bytes()
                .expect("native PNG buffer")
                .into_owned()
        );
    }

    #[test]
    fn push_rows_rgba8_single_row_at_a_time() {
        use zencodec::encode::{EncodeDeclaration, EncodeJob, EncoderConfig, RowEncoder};

        let w = 3u32;
        let h = 4u32;
        let pixels: Vec<Rgba<u8>> = (0..w * h)
            .map(|i| Rgba {
                r: (i * 5) as u8,
                g: (i * 11) as u8,
                b: (i * 17) as u8,
                a: 255,
            })
            .collect();
        let img = Img::new(pixels, w as usize, h as usize);

        let config = PngEncoderConfig::new();
        let mut encoder = config
            .clone()
            .job()
            .row_encoder(&EncodeDeclaration::new(w, h, PixelFormat::RGBA8_SRGB))
            .unwrap();
        for y in 0..h {
            let strip = img.sub_image(0, y as usize, w as usize, 1);
            encoder
                .push_rows(crate::pixel::view_from_imgref(strip).unwrap())
                .unwrap();
        }
        let output = encoder.finish().unwrap();

        let decoded =
            crate::decode(output.data(), &crate::PngDecodeConfig::strict(), None).unwrap();
        assert_eq!(decoded.info.width, w);
        assert_eq!(decoded.info.height, h);
    }

    #[test]
    fn push_rows_all_at_once() {
        use zencodec::encode::{EncodeDeclaration, EncodeJob, EncoderConfig, RowEncoder};

        let w = 8u32;
        let h = 8u32;
        let pixels: Vec<Rgb<u8>> = vec![
            Rgb {
                r: 128,
                g: 64,
                b: 32,
            };
            (w * h) as usize
        ];
        let img = Img::new(pixels, w as usize, h as usize);

        let config = PngEncoderConfig::new();
        let mut encoder = config
            .clone()
            .job()
            .row_encoder(&EncodeDeclaration::new(w, h, PixelFormat::RGB8_SRGB))
            .unwrap();
        encoder
            .push_rows(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();
        let output = encoder.finish().unwrap();

        let decoded =
            crate::decode(output.data(), &crate::PngDecodeConfig::strict(), None).unwrap();
        assert_eq!(decoded.info.width, w);
        assert_eq!(decoded.info.height, h);
    }

    #[test]
    fn push_rows_gray8() {
        use zencodec::encode::{EncodeDeclaration, EncodeJob, EncoderConfig, RowEncoder};

        let w = 5u32;
        let h = 3u32;
        let pixels: Vec<Gray<u8>> = (0..w * h).map(|i| Gray::new((i * 17) as u8)).collect();
        let img = Img::new(pixels, w as usize, h as usize);

        let config = PngEncoderConfig::new();
        let mut encoder = config
            .clone()
            .job()
            .row_encoder(&EncodeDeclaration::new(w, h, PixelFormat::GRAY8_SRGB))
            .unwrap();
        encoder
            .push_rows(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();
        let output = encoder.finish().unwrap();

        let decoded =
            crate::decode(output.data(), &crate::PngDecodeConfig::strict(), None).unwrap();
        assert_eq!(decoded.info.width, w);
        assert_eq!(decoded.info.height, h);
    }

    #[test]
    fn push_rows_finish_without_push_errors() {
        use zencodec::encode::{EncodeDeclaration, EncodeJob, EncoderConfig, RowEncoder};

        let config = PngEncoderConfig::new();
        let encoder = config
            .clone()
            .job()
            .row_encoder(&EncodeDeclaration::new(4, 4, PixelFormat::RGB8_SRGB))
            .unwrap();
        assert!(encoder.finish().is_err());
    }

    #[test]
    fn push_rows_overflow_errors() {
        use zencodec::encode::{EncodeDeclaration, EncodeJob, EncoderConfig, RowEncoder};

        let w = 2u32;
        let h = 2u32;
        let pixels: Vec<Rgb<u8>> = vec![Rgb { r: 0, g: 0, b: 0 }; (w * 3) as usize]; // 3 rows worth
        let img = Img::new(pixels, w as usize, 3);

        let config = PngEncoderConfig::new();
        let mut encoder = config
            .clone()
            .job()
            .row_encoder(&EncodeDeclaration::new(w, h, PixelFormat::RGB8_SRGB))
            .unwrap();
        // Pushing 3 rows when canvas is 2 tall should error
        let result = encoder.push_rows(crate::pixel::view_from_imgref(img.as_ref()).unwrap());
        assert!(result.is_err());
    }

    #[test]
    fn push_rows_matches_encode_output() {
        // Verify push_rows produces byte-identical output to encode()
        use zencodec::encode::{EncodeDeclaration, EncodeJob, Encoder, EncoderConfig, RowEncoder};

        let w = 16u32;
        let h = 16u32;
        let pixels: Vec<Rgba<u8>> = (0..w * h)
            .map(|i| Rgba {
                r: (i % 256) as u8,
                g: ((i * 3) % 256) as u8,
                b: ((i * 7) % 256) as u8,
                a: 255,
            })
            .collect();
        let img = Img::new(pixels, w as usize, h as usize);

        // push_rows path
        let config = PngEncoderConfig::new().with_generic_effort(3);
        let mut encoder = config
            .clone()
            .job()
            .row_encoder(&EncodeDeclaration::new(w, h, PixelFormat::RGBA8_SRGB))
            .unwrap();
        for y in (0..h).step_by(4) {
            let rows = (h - y).min(4);
            let strip = img.sub_image(0, y as usize, w as usize, rows as usize);
            encoder
                .push_rows(crate::pixel::view_from_imgref(strip).unwrap())
                .unwrap();
        }
        let push_out = encoder.finish().unwrap();

        // encode() path
        let one_enc = config.clone().job().encoder().unwrap();
        let one_out = one_enc
            .encode(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();

        // Should decode to identical pixels
        let dec_push =
            crate::decode(push_out.data(), &crate::PngDecodeConfig::strict(), None).unwrap();
        let dec_one =
            crate::decode(one_out.data(), &crate::PngDecodeConfig::strict(), None).unwrap();
        assert_eq!(
            dec_push
                .pixels
                .as_view()
                .to_contiguous_bytes()
                .expect("native PNG buffer")
                .into_owned(),
            dec_one
                .pixels
                .as_view()
                .to_contiguous_bytes()
                .expect("native PNG buffer")
                .into_owned()
        );
    }

    #[test]
    fn push_rows_caps_advertised() {
        use zencodec::encode::EncoderConfig;

        let caps = PngEncoderConfig::capabilities();
        assert!(caps.supports(zencodec::UnsupportedOperation::RowLevelEncode));
    }

    #[test]
    fn push_rows_infer_canvas_width() {
        // If canvas_size not set, width inferred from first push on internal push_rows_inner
        use zencodec::encode::{EncodeJob, EncoderConfig};

        let w = 4u32;
        let h = 2u32;
        let pixels: Vec<Rgb<u8>> = vec![
            Rgb {
                r: 100,
                g: 100,
                b: 100,
            };
            (w * h) as usize
        ];
        let img = Img::new(pixels, w as usize, h as usize);

        let config = PngEncoderConfig::new();
        let mut encoder = config.clone().job().encoder().unwrap(); // no with_canvas_size
        encoder
            .push_rows_inner(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();
        let output = encoder.finish_inner().unwrap();

        let decoded =
            crate::decode(output.data(), &crate::PngDecodeConfig::strict(), None).unwrap();
        assert_eq!(decoded.info.width, w);
        assert_eq!(decoded.info.height, h);
    }

    // ── True streaming (effort 0) tests ─────────────────────────────

    #[test]
    fn streaming_effort0_rgb8_roundtrip() {
        use zencodec::encode::{EncodeDeclaration, EncodeJob, Encoder, EncoderConfig, RowEncoder};

        let w = 4u32;
        let h = 6u32;
        let pixels: Vec<Rgb<u8>> = (0..w * h)
            .map(|i| Rgb {
                r: (i * 7) as u8,
                g: (i * 13) as u8,
                b: (i * 19) as u8,
            })
            .collect();
        let img = Img::new(pixels.clone(), w as usize, h as usize);

        // Effort 0 → true streaming path
        let config = PngEncoderConfig::new().with_compression(crate::Compression::None);
        let mut encoder = config
            .clone()
            .job()
            .row_encoder(&EncodeDeclaration::new(w, h, PixelFormat::RGB8_SRGB))
            .unwrap();
        for strip_y in (0..h).step_by(2) {
            let strip = img.sub_image(0, strip_y as usize, w as usize, 2);
            encoder
                .push_rows(crate::pixel::view_from_imgref(strip).unwrap())
                .unwrap();
        }
        let output = encoder.finish().unwrap();

        // Decode and verify pixel-exact
        let decoded =
            crate::decode(output.data(), &crate::PngDecodeConfig::strict(), None).unwrap();
        assert_eq!(decoded.info.width, w);
        assert_eq!(decoded.info.height, h);

        // Compare with one-shot encode at effort 0
        let oneshot = config
            .job()
            .encoder()
            .unwrap()
            .encode(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();
        let decoded_one =
            crate::decode(oneshot.data(), &crate::PngDecodeConfig::strict(), None).unwrap();
        assert_eq!(
            decoded
                .pixels
                .as_view()
                .to_contiguous_bytes()
                .expect("native PNG buffer")
                .into_owned(),
            decoded_one
                .pixels
                .as_view()
                .to_contiguous_bytes()
                .expect("native PNG buffer")
                .into_owned()
        );
    }

    #[test]
    fn streaming_effort0_rgba8_single_row() {
        use zencodec::encode::{EncodeDeclaration, EncodeJob, EncoderConfig, RowEncoder};

        let w = 3u32;
        let h = 4u32;
        let pixels: Vec<Rgba<u8>> = (0..w * h)
            .map(|i| Rgba {
                r: (i * 5) as u8,
                g: (i * 11) as u8,
                b: (i * 17) as u8,
                a: 200,
            })
            .collect();
        let img = Img::new(pixels, w as usize, h as usize);

        let config = PngEncoderConfig::new().with_compression(crate::Compression::None);
        let mut encoder = config
            .clone()
            .job()
            .row_encoder(&EncodeDeclaration::new(w, h, PixelFormat::RGBA8_SRGB))
            .unwrap();
        for y in 0..h {
            let strip = img.sub_image(0, y as usize, w as usize, 1);
            encoder
                .push_rows(crate::pixel::view_from_imgref(strip).unwrap())
                .unwrap();
        }
        let output = encoder.finish().unwrap();

        let decoded =
            crate::decode(output.data(), &crate::PngDecodeConfig::strict(), None).unwrap();
        assert_eq!(decoded.info.width, w);
        assert_eq!(decoded.info.height, h);
    }

    #[test]
    fn streaming_effort0_gray8() {
        use zencodec::encode::{EncodeDeclaration, EncodeJob, EncoderConfig, RowEncoder};

        let w = 8u32;
        let h = 4u32;
        let pixels: Vec<Gray<u8>> = (0..w * h).map(|i| Gray(i as u8)).collect();
        let img = Img::new(pixels, w as usize, h as usize);

        let config = PngEncoderConfig::new().with_compression(crate::Compression::None);
        let mut encoder = config
            .clone()
            .job()
            .row_encoder(&EncodeDeclaration::new(w, h, PixelFormat::GRAY8_SRGB))
            .unwrap();
        encoder
            .push_rows(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();
        let output = encoder.finish().unwrap();

        let decoded =
            crate::decode(output.data(), &crate::PngDecodeConfig::strict(), None).unwrap();
        assert_eq!(decoded.info.width, w);
        assert_eq!(decoded.info.height, h);
    }

    #[test]
    fn streaming_effort0_matches_oneshot_effort0() {
        // True streaming at effort 0 should produce byte-identical output
        // to one-shot encode at effort 0 (both use stored DEFLATE + None filter).
        use zencodec::encode::{EncodeDeclaration, EncodeJob, Encoder, EncoderConfig, RowEncoder};

        let w = 16u32;
        let h = 12u32;
        let pixels: Vec<Rgb<u8>> = (0..w * h)
            .map(|i| Rgb {
                r: (i * 3 + 7) as u8,
                g: (i * 5 + 11) as u8,
                b: (i * 7 + 13) as u8,
            })
            .collect();
        let img = Img::new(pixels, w as usize, h as usize);

        let config = PngEncoderConfig::new().with_compression(crate::Compression::None);

        // One-shot encode
        let oneshot = config
            .clone()
            .job()
            .encoder()
            .unwrap()
            .encode(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();

        // Streaming encode (3 rows at a time)
        let mut encoder = config
            .job()
            .row_encoder(&EncodeDeclaration::new(w, h, PixelFormat::RGB8_SRGB))
            .unwrap();
        for strip_y in (0..h).step_by(3) {
            let strip_h = (h - strip_y).min(3);
            let strip = img.sub_image(0, strip_y as usize, w as usize, strip_h as usize);
            encoder
                .push_rows(crate::pixel::view_from_imgref(strip).unwrap())
                .unwrap();
        }
        let streaming = encoder.finish().unwrap();

        // Byte-identical output
        assert_eq!(oneshot.data(), streaming.data());
    }

    #[test]
    fn streaming_effort0_large_row() {
        // Test rows that exceed 65535 bytes (stored block boundary).
        // 16384 × 4 = 65536 bytes per row → must split across blocks.
        use zencodec::encode::{EncodeDeclaration, EncodeJob, Encoder, EncoderConfig, RowEncoder};

        let w = 16384u32;
        let h = 2u32;
        // Use non-opaque alpha to prevent auto-optimization (RGBA→RGB strip)
        let pixels: Vec<Rgba<u8>> = (0..w * h)
            .map(|i| Rgba {
                r: (i % 251) as u8,
                g: (i % 241) as u8,
                b: (i % 239) as u8,
                a: 200,
            })
            .collect();
        let img = Img::new(pixels, w as usize, h as usize);

        let config = PngEncoderConfig::new().with_compression(crate::Compression::None);
        let mut encoder = config
            .clone()
            .job()
            .row_encoder(&EncodeDeclaration::new(w, h, PixelFormat::RGBA8_SRGB))
            .unwrap();
        for y in 0..h {
            let strip = img.sub_image(0, y as usize, w as usize, 1);
            encoder
                .push_rows(crate::pixel::view_from_imgref(strip).unwrap())
                .unwrap();
        }
        let output = encoder.finish().unwrap();

        let decoded =
            crate::decode(output.data(), &crate::PngDecodeConfig::strict(), None).unwrap();
        assert_eq!(decoded.info.width, w);
        assert_eq!(decoded.info.height, h);

        // Verify byte-identical with one-shot (both RGBA, no auto-opt)
        let oneshot = config
            .job()
            .encoder()
            .unwrap()
            .encode(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();
        assert_eq!(oneshot.data(), output.data());
    }

    #[test]
    fn streaming_effort0_fallback_without_canvas_height() {
        // Without canvas_height, internal push_rows_inner at effort 0 falls back
        // to buffered mode (can't pre-compute IDAT size), still producing valid output.
        use zencodec::encode::{EncodeJob, EncoderConfig};

        let w = 4u32;
        let h = 3u32;
        let pixels: Vec<Rgb<u8>> = vec![
            Rgb {
                r: 50,
                g: 100,
                b: 150,
            };
            (w * h) as usize
        ];
        let img = Img::new(pixels, w as usize, h as usize);

        let config = PngEncoderConfig::new().with_compression(crate::Compression::None);
        let mut encoder = config.clone().job().encoder().unwrap(); // no with_canvas_size
        encoder
            .push_rows_inner(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();
        let output = encoder.finish_inner().unwrap();

        let decoded =
            crate::decode(output.data(), &crate::PngDecodeConfig::strict(), None).unwrap();
        assert_eq!(decoded.info.width, w);
        assert_eq!(decoded.info.height, h);
    }

    // ── Pre-filtered streaming (effort 1) tests ─────────────────────

    #[test]
    fn streaming_effort1_rgb8_roundtrip() {
        use zencodec::encode::{EncodeDeclaration, EncodeJob, Encoder, EncoderConfig, RowEncoder};

        let w = 8u32;
        let h = 6u32;
        let pixels: Vec<Rgb<u8>> = (0..w * h)
            .map(|i| Rgb {
                r: (i * 7) as u8,
                g: (i * 13) as u8,
                b: (i * 19) as u8,
            })
            .collect();
        let img = Img::new(pixels.clone(), w as usize, h as usize);

        let config = PngEncoderConfig::new().with_compression(crate::Compression::Fastest);
        let mut encoder = config
            .clone()
            .job()
            .row_encoder(&EncodeDeclaration::new(w, h, PixelFormat::RGB8_SRGB))
            .unwrap();
        for strip_y in (0..h).step_by(2) {
            let strip = img.sub_image(0, strip_y as usize, w as usize, 2);
            encoder
                .push_rows(crate::pixel::view_from_imgref(strip).unwrap())
                .unwrap();
        }
        let output = encoder.finish().unwrap();

        let decoded =
            crate::decode(output.data(), &crate::PngDecodeConfig::strict(), None).unwrap();
        assert_eq!(decoded.info.width, w);
        assert_eq!(decoded.info.height, h);

        // Pixel-exact match with one-shot
        let oneshot = config
            .job()
            .encoder()
            .unwrap()
            .encode(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();
        let decoded_one =
            crate::decode(oneshot.data(), &crate::PngDecodeConfig::strict(), None).unwrap();
        assert_eq!(
            decoded
                .pixels
                .as_view()
                .to_contiguous_bytes()
                .expect("native PNG buffer")
                .into_owned(),
            decoded_one
                .pixels
                .as_view()
                .to_contiguous_bytes()
                .expect("native PNG buffer")
                .into_owned()
        );
    }

    #[test]
    fn streaming_effort1_matches_oneshot_bytes() {
        // Pre-filtered streaming at effort 1 should produce byte-identical
        // output to one-shot encode at effort 1 (both use Paeth + png(1)).
        use zencodec::encode::{EncodeDeclaration, EncodeJob, Encoder, EncoderConfig, RowEncoder};

        let w = 12u32;
        let h = 8u32;
        let pixels: Vec<Rgb<u8>> = (0..w * h)
            .map(|i| Rgb {
                r: (i * 3 + 7) as u8,
                g: (i * 5 + 11) as u8,
                b: (i * 7 + 13) as u8,
            })
            .collect();
        let img = Img::new(pixels, w as usize, h as usize);

        let config = PngEncoderConfig::new().with_compression(crate::Compression::Fastest);

        let oneshot = config
            .clone()
            .job()
            .encoder()
            .unwrap()
            .encode(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();

        let mut encoder = config
            .job()
            .row_encoder(&EncodeDeclaration::new(w, h, PixelFormat::RGB8_SRGB))
            .unwrap();
        for strip_y in (0..h).step_by(3) {
            let strip_h = (h - strip_y).min(3);
            let strip = img.sub_image(0, strip_y as usize, w as usize, strip_h as usize);
            encoder
                .push_rows(crate::pixel::view_from_imgref(strip).unwrap())
                .unwrap();
        }
        let streaming = encoder.finish().unwrap();

        // Byte-identical (no auto-opt for RGB)
        assert_eq!(oneshot.data(), streaming.data());
    }

    #[test]
    fn streaming_effort1_smaller_than_effort0() {
        // Effort 1 (Paeth + png(1)) should compress better than effort 0 (None + Store).
        use zencodec::encode::{EncodeDeclaration, EncodeJob, EncoderConfig, RowEncoder};

        let w = 64u32;
        let h = 64u32;
        // Smooth gradient compresses well with Paeth
        let pixels: Vec<Rgb<u8>> = (0..w * h)
            .map(|i| {
                let x = (i % w) as u8;
                let y = (i / w) as u8;
                Rgb {
                    r: x,
                    g: y,
                    b: x.wrapping_add(y),
                }
            })
            .collect();
        let img = Img::new(pixels, w as usize, h as usize);

        let config0 = PngEncoderConfig::new().with_compression(crate::Compression::None);
        let config1 = PngEncoderConfig::new().with_compression(crate::Compression::Fastest);

        let decl = EncodeDeclaration::new(w, h, PixelFormat::RGB8_SRGB);
        let mut enc0 = config0.job().row_encoder(&decl).unwrap();
        let mut enc1 = config1.job().row_encoder(&decl).unwrap();

        enc0.push_rows(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();
        enc1.push_rows(crate::pixel::view_from_imgref(img.as_ref()).unwrap())
            .unwrap();

        let out0 = enc0.finish().unwrap();
        let out1 = enc1.finish().unwrap();

        assert!(
            out1.data().len() < out0.data().len(),
            "effort 1 ({}) should be smaller than effort 0 ({})",
            out1.data().len(),
            out0.data().len()
        );
    }

    #[test]
    fn streaming_effort1_rgba8_single_row() {
        use zencodec::encode::{EncodeDeclaration, EncodeJob, EncoderConfig, RowEncoder};

        let w = 5u32;
        let h = 4u32;
        let pixels: Vec<Rgba<u8>> = (0..w * h)
            .map(|i| Rgba {
                r: (i * 5) as u8,
                g: (i * 11) as u8,
                b: (i * 17) as u8,
                a: 200,
            })
            .collect();
        let img = Img::new(pixels, w as usize, h as usize);

        let config = PngEncoderConfig::new().with_compression(crate::Compression::Fastest);
        let mut encoder = config
            .clone()
            .job()
            .row_encoder(&EncodeDeclaration::new(w, h, PixelFormat::RGBA8_SRGB))
            .unwrap();
        for y in 0..h {
            let strip = img.sub_image(0, y as usize, w as usize, 1);
            encoder
                .push_rows(crate::pixel::view_from_imgref(strip).unwrap())
                .unwrap();
        }
        let output = encoder.finish().unwrap();

        let decoded =
            crate::decode(output.data(), &crate::PngDecodeConfig::strict(), None).unwrap();
        assert_eq!(decoded.info.width, w);
        assert_eq!(decoded.info.height, h);
    }

    // ── Fix verification tests ──

    #[test]
    fn output_info_returns_gray8_for_grayscale_png() {
        // Encode a grayscale image
        let pixels: Vec<Gray<u8>> = vec![Gray(128); 16];
        let img = Img::new(pixels, 4, 4);
        let enc = PngEncoderConfig::new();
        let output = enc
            .encode_gray8(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::GRAY_SRGB)
                    .unwrap(),
            )
            .unwrap();

        // output_info() should report GRAY8_SRGB, not RGB8_SRGB
        let dec = PngDecoderConfig::new();
        let info = dec.job().output_info(output.data()).unwrap();
        assert_eq!(info.width, 4);
        assert_eq!(info.height, 4);
        assert_eq!(
            info.native_format,
            PixelFormat::GRAY8_SRGB,
            "grayscale PNG should report GRAY8_SRGB, not {:?}",
            info.native_format
        );
    }

    #[test]
    fn output_info_returns_gray16_for_grayscale16_png() {
        // Encode a 16-bit grayscale image.
        // Use a value with non-zero low byte (32769 = 0x8001) to prevent
        // the optimizer from reducing it to 8-bit.
        let pixels: Vec<Gray<u16>> = vec![Gray(32769); 16];
        let img = Img::new(pixels, 4, 4);
        let enc = PngEncoderConfig::new();
        let output = enc
            .encode_gray16(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::GRAY_SRGB)
                    .unwrap(),
            )
            .unwrap();

        let dec = PngDecoderConfig::new();
        let info = dec.job().output_info(output.data()).unwrap();
        assert_eq!(
            info.native_format,
            PixelFormat::GRAY16_SRGB,
            "16-bit grayscale PNG should report GRAY16_SRGB, not {:?}",
            info.native_format
        );
    }

    #[test]
    fn output_info_returns_rgb8_for_rgb_png() {
        // Encode an RGB image
        let pixels: Vec<Rgb<u8>> = vec![
            Rgb {
                r: 100,
                g: 150,
                b: 200,
            };
            16
        ];
        let img = Img::new(pixels, 4, 4);
        let enc = PngEncoderConfig::new();
        let output = enc
            .encode_rgb8(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB)
                    .unwrap(),
            )
            .unwrap();

        let dec = PngDecoderConfig::new();
        let info = dec.job().output_info(output.data()).unwrap();
        assert_eq!(
            info.native_format,
            PixelFormat::RGB8_SRGB,
            "RGB PNG should report RGB8_SRGB, not {:?}",
            info.native_format
        );
    }

    #[test]
    fn output_info_returns_rgba8_for_rgba_png() {
        let pixels: Vec<Rgba<u8>> = vec![
            Rgba {
                r: 100,
                g: 150,
                b: 200,
                a: 128,
            };
            16
        ];
        let img = Img::new(pixels, 4, 4);
        let enc = PngEncoderConfig::new();
        let output = enc
            .encode_rgba8(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                    .unwrap(),
            )
            .unwrap();

        let dec = PngDecoderConfig::new();
        let info = dec.job().output_info(output.data()).unwrap();
        assert_eq!(
            info.native_format,
            PixelFormat::RGBA8_SRGB,
            "RGBA PNG should report RGBA8_SRGB, not {:?}",
            info.native_format
        );
    }

    #[test]
    fn apng_finish_respects_stop_token() {
        use enough::{Stop, StopReason};
        use zencodec::encode::AnimationFrameEncoder;

        /// A Stop that always says "stop now".
        struct AlreadyCancelled;
        impl Stop for AlreadyCancelled {
            fn check(&self) -> Result<(), StopReason> {
                Err(StopReason::Cancelled)
            }
        }

        let config = PngEncoderConfig::new();
        let job = config
            .clone()
            .job()
            .with_canvas_size(4, 4)
            .with_loop_count(Some(0));
        let mut enc = job.animation_frame_encoder().unwrap();

        // Push one frame
        let pixels: Vec<Rgba<u8>> = vec![
            Rgba {
                r: 0,
                g: 0,
                b: 0,
                a: 255,
            };
            16
        ];
        let img = imgref::ImgVec::new(pixels, 4, 4);
        enc.push_frame(
            crate::pixel::view_from_imgref(img.as_ref()).unwrap(),
            zencodec::animation::FrameDuration::from_millis(100),
            None,
        )
        .unwrap();

        // finish() with a cancelled stop token should fail
        let result = enc.finish(Some(&zencodec::how_far::StopOnly::borrowed(
            &AlreadyCancelled,
        )));
        assert!(result.is_err(), "finish with cancelled stop should fail");
        // Pattern B: `AnimationFrameEncoder::finish` returns the `At<CodecError>`
        // envelope, so the cancellation surfaces as the `Cancelled` category.
        use zencodec::errors::CategorizedError;
        let err = result.unwrap_err();
        assert_eq!(
            err.category(),
            zencodec::ErrorCategory::Stopped(enough::StopReason::Cancelled),
            "expected a cancellation error, got: {err}"
        );
    }

    #[test]
    fn apng_finish_succeeds_without_stop_token() {
        use zencodec::encode::AnimationFrameEncoder;

        let config = PngEncoderConfig::new();
        let job = config
            .clone()
            .job()
            .with_canvas_size(4, 4)
            .with_loop_count(Some(0));
        let mut enc = job.animation_frame_encoder().unwrap();

        let pixels: Vec<Rgba<u8>> = vec![
            Rgba {
                r: 255,
                g: 0,
                b: 0,
                a: 255,
            };
            16
        ];
        let img = imgref::ImgVec::new(pixels, 4, 4);
        enc.push_frame(
            crate::pixel::view_from_imgref(img.as_ref()).unwrap(),
            zencodec::animation::FrameDuration::from_millis(100),
            None,
        )
        .unwrap();

        // finish() without stop token should succeed
        let result = enc.finish(None);
        assert!(
            result.is_ok(),
            "finish without stop should succeed: {:?}",
            result.err()
        );
    }

    #[test]
    fn apng_pixels_to_rgba8_rejects_unsupported_format() {
        use zencodec::encode::AnimationFrameEncoder;

        let config = PngEncoderConfig::new();
        let job = config
            .clone()
            .job()
            .with_canvas_size(4, 4)
            .with_loop_count(Some(0));
        let mut enc = job.animation_frame_encoder().unwrap();

        // Float input needs an explicit transfer/depth conversion before APNG.
        let pixels: Vec<Rgba<f32>> = vec![
            Rgba {
                r: 0.1,
                g: 0.2,
                b: 0.3,
                a: 1.0,
            };
            16
        ];
        let img = imgref::ImgVec::new(pixels, 4, 4);
        let result = enc.push_frame(
            crate::pixel::view_from_imgref(img.as_ref()).unwrap(),
            zencodec::animation::FrameDuration::from_millis(100),
            None,
        );
        assert!(result.is_err(), "float RGBA should be rejected");
        let err = result.unwrap_err();
        // A well-formed request for a pixel format this encoder doesn't
        // negotiate is the caller-request `UnsupportedOperation` axis, not a
        // malformed buffer — matches the same `SampleLayout` routing used by
        // `push_rows` elsewhere in this codec.
        use zencodec::errors::CategorizedError;
        assert_eq!(
            err.category(),
            zencodec::ErrorCategory::Request(zencodec::errors::RequestError::Unsupported(
                zencodec::UnsupportedOperation::PixelFormat
            ))
        );
        let msg = alloc::format!("{err}");
        assert!(
            msg.contains("pixel_format") || msg.contains("unsupported operation"),
            "error should mention the unsupported pixel_format operation, got: {msg}"
        );
    }

    #[test]
    fn apng_pixels_to_rgba8_handles_gray8() {
        use zencodec::encode::AnimationFrameEncoder;

        let config = PngEncoderConfig::new();
        let job = config
            .clone()
            .job()
            .with_canvas_size(4, 4)
            .with_loop_count(Some(0));
        let mut enc = job.animation_frame_encoder().unwrap();

        // Push a Gray8 frame — should be accepted and converted to RGBA8
        let pixels: Vec<Gray<u8>> = vec![Gray(128); 16];
        let img = imgref::ImgVec::new(pixels, 4, 4);
        enc.push_frame(
            crate::pixel::view_from_imgref(img.as_ref()).unwrap(),
            zencodec::animation::FrameDuration::from_millis(100),
            None,
        )
        .unwrap();

        // Finish and verify it produces valid output
        let output = enc.finish(None).unwrap();
        assert!(!output.data().is_empty());
        assert_eq!(output.format(), ImageFormat::Png);

        // Verify round-trip: decode and check pixel values
        let decoded = crate::decode::decode(output.data(), &PngDecodeConfig::none(), None).unwrap();
        assert_eq!(decoded.info.width, 4);
        assert_eq!(decoded.info.height, 4);
    }

    /// Decoding an RGB-only PNG into an RGBA8/BGRA8 target must flag the
    /// output descriptor's alpha mode as `Opaque` — the alpha bytes were
    /// synthesized (all 0xFF) by the conversion, not carried by the source.
    #[test]
    fn decode_rgb_source_to_bgra8_reports_opaque_alpha() {
        use zenpixels::AlphaMode;

        let enc = PngEncoderConfig::new();
        let pixels = vec![
            Rgb {
                r: 10u8,
                g: 20,
                b: 30,
            };
            16
        ];
        let img = Img::new(pixels, 4, 4);
        let encoded = enc
            .encode_rgb8(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB)
                    .unwrap(),
            )
            .unwrap();

        let dec = PngDecoderConfig::new();
        let job = dec.job();
        let decoder = job
            .decoder(
                alloc::borrow::Cow::Borrowed(encoded.data()),
                &[PixelFormat::BGRA8_SRGB],
            )
            .unwrap();
        let out = decoder.decode().unwrap();
        assert!(!out.info().has_alpha, "container reports no alpha source");
        let desc = out.into_buffer().format().clone();
        assert_eq!(desc.color().alpha(), AlphaMode::Opaque);
        assert_eq!(desc.layout(), PixelFormat::BGRA8_SRGB.layout());
    }

    /// A cICP BT.2100-PQ source re-tags the decode descriptor: PQ transfer +
    /// BT.2020 primaries instead of the sRGB default, at probe
    /// (`output_info`), full-decode, and negotiated-layout level. The decoded
    /// bytes are the stored code values either way — cICP changes the
    /// interpretation, not the pixels — so downstream conversion applies the
    /// PQ EOTF instead of the sRGB curve (native HDR rendering).
    #[test]
    fn decode_descriptor_carries_cicp_pq_hdr() {
        use zencodec::decode::{Decode, DecodeJob, DecoderConfig};
        use zenpixels::{Primaries, SampleType, Transfer};

        let pixels = vec![
            Rgb::<u16> {
                r: 1000,
                g: 20000,
                b: 60000,
            };
            16
        ];
        let img = Img::new(pixels, 4, 4);
        let meta = Metadata::none().with_cicp(zencodec::Cicp::BT2100_PQ_RGB);
        let encoded = crate::encode::encode_rgb16(
            zenpixels::PixelView::from_imgref(
                img.as_ref(),
                zenpixels::ColorSpace::untagged(3, zenpixels::AlphaMode::None),
            )
            .unwrap(),
            Some(&meta),
            &crate::encode::EncodeConfig::default(),
            None,
        )
        .unwrap();

        let cicp = crate::chunk::ChunkIter::new(&encoded)
            .map(Result::unwrap)
            .find(|chunk| &chunk.chunk_type == b"cICP")
            .unwrap();
        assert_eq!(cicp.data, [9, 16, 0, 1]);
        let mut oracle = png::Decoder::new(std::io::Cursor::new(&encoded))
            .read_info()
            .unwrap();
        let mut sample_bytes = [0; 4 * 4 * 6];
        let frame = oracle.next_frame(&mut sample_bytes).unwrap();
        assert_eq!(frame.color_type, png::ColorType::Rgb);
        assert_eq!(frame.bit_depth, png::BitDepth::Sixteen);
        assert_eq!(
            sample_bytes.as_slice(),
            [0x03, 0xe8, 0x4e, 0x20, 0xea, 0x60].repeat(16)
        );

        // Probe level: output_info's native format carries PQ + BT.2020.
        let dec = PngDecoderConfig::new();
        let oi = dec.clone().job().output_info(&encoded).unwrap();
        assert!(matches!(
            oi.native_format.color(),
            ColorSpace::Rgb {
                transfer: Transfer::Pq,
                primaries: Primaries::Bt2020,
                ..
            }
        ));
        assert_eq!(oi.native_format.layout().sample(), SampleType::U16);

        // Full decode (native format): buffer descriptor carries PQ + BT.2020.
        let out = dec
            .clone()
            .job()
            .decoder(alloc::borrow::Cow::Borrowed(encoded.as_slice()), &[])
            .unwrap()
            .decode()
            .unwrap();
        let desc = out.into_buffer().format().clone();
        assert!(matches!(
            desc.color(),
            ColorSpace::Rgb {
                transfer: Transfer::Pq,
                primaries: Primaries::Bt2020,
                ..
            }
        ));
        assert_eq!(desc.layout().sample(), SampleType::U16);

        // Negotiated layout conversion (RGB16 -> RGBA16) keeps the cICP
        // signaling: depth/layout changes don't alter the code-value encoding.
        let out = dec
            .job()
            .decoder(
                alloc::borrow::Cow::Borrowed(encoded.as_slice()),
                &[PixelFormat::RGBA16_SRGB],
            )
            .unwrap()
            .decode()
            .unwrap();
        let desc = out.into_buffer().format().clone();
        assert!(matches!(
            desc.color(),
            ColorSpace::Rgb {
                transfer: Transfer::Pq,
                primaries: Primaries::Bt2020,
                ..
            }
        ));
    }

    /// An SDR PNG without cICP keeps the plain sRGB descriptor — the
    /// enrichment is a no-op when no cICP chunk is present.
    #[test]
    fn decode_descriptor_without_cicp_stays_srgb() {
        use zencodec::decode::{DecodeJob, DecoderConfig};
        use zenpixels::{Primaries, Transfer};

        let enc = PngEncoderConfig::new();
        let pixels = vec![
            Rgb {
                r: 10u8,
                g: 20,
                b: 30,
            };
            16
        ];
        let img = Img::new(pixels, 4, 4);
        let encoded = enc
            .encode_rgb8(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB)
                    .unwrap(),
            )
            .unwrap();

        let dec = PngDecoderConfig::new();
        let oi = dec.job().output_info(encoded.data()).unwrap();
        assert!(matches!(
            oi.native_format.color(),
            ColorSpace::Rgb {
                transfer: Transfer::Srgb,
                primaries: Primaries::Bt709,
                ..
            }
        ));
    }

    /// Decoding an RGBA source (with real alpha variation) keeps the
    /// descriptor's alpha mode as `Straight` — we don't scan pixels, only
    /// use container-level information.
    #[test]
    fn decode_rgba_source_keeps_straight_alpha_without_scan() {
        use zenpixels::AlphaMode;

        let enc = PngEncoderConfig::new();
        // Vary alpha so the encoder can't downcast to indexed/RGB.
        let mut pixels: Vec<Rgba<u8>> = Vec::with_capacity(16);
        for i in 0..16u8 {
            pixels.push(Rgba {
                r: i.wrapping_mul(17),
                g: 20,
                b: 30,
                a: if i == 0 { 128 } else { 255 },
            });
        }
        let img = Img::new(pixels, 4, 4);
        let encoded = enc
            .encode_rgba8(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                    .unwrap(),
            )
            .unwrap();

        let dec = PngDecoderConfig::new();
        let job = dec.job();
        let decoder = job
            .decoder(
                alloc::borrow::Cow::Borrowed(encoded.data()),
                &[PixelFormat::BGRA8_SRGB],
            )
            .unwrap();
        let out = decoder.decode().unwrap();
        assert!(out.info().has_alpha);
        assert_eq!(
            out.into_buffer().format().color().alpha(),
            AlphaMode::Straight,
        );
    }
}

/// `push_rows` strip streaming (efforts 1-15 with downcasts off, at least
/// two strips) must write exactly the bytes a one-shot multi-threaded encode
/// of the same rows writes, for every pixel format it converts, whatever
/// the push sizes.
#[cfg(test)]
mod strip_stream_tests {
    use super::PngEncoderConfig;
    use crate::Compression;
    use zencodec::ThreadingPolicy;
    use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
    use zenpixels::{PixelFormat, PixelView};

    /// Deterministic content with smooth areas, edges and noise, so screening
    /// picks different filters in different strips.
    fn pixels(w: usize, h: usize, bpp: usize, seed: u32) -> Vec<u8> {
        let mut x = seed.wrapping_mul(2_654_435_761) | 1;
        let mut out = Vec::with_capacity(w * h * bpp);
        for y in 0..h {
            for i in 0..w * bpp {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                let smooth = ((i / bpp + y) / 3) as u32;
                let v = if (y / 64) % 3 == 0 {
                    smooth
                } else {
                    smooth ^ (x & 0x0f)
                };
                out.push(v as u8);
            }
        }
        out
    }

    fn config(effort: u32) -> PngEncoderConfig {
        // The one-shot reference runs the multi-threaded strip encoder.
        PngEncoderConfig::new()
            .with_compression(Compression::Effort(effort))
            .with_downcast(crate::encode::DowncastFlags::none())
            .with_threading(ThreadingPolicy::Parallel)
            .with_max_threads(4)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn oneshot(effort: u32, px: PixelView<'_>) -> Vec<u8> {
        config(effort)
            .job()
            .encoder()
            .unwrap()
            .encode(px)
            .unwrap()
            .data()
            .to_vec()
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn streamed(
        threads: usize,
        effort: u32,
        data: &[u8],
        w: u32,
        h: u32,
        desc: PixelFormat,
        chunk: u32,
    ) -> Vec<u8> {
        let stride = w as usize * desc.layout().bytes_per_pixel();
        let policy = if threads > 1 {
            ThreadingPolicy::Parallel
        } else {
            ThreadingPolicy::Sequential
        };
        let cfg = config(effort)
            .with_threading(policy)
            .with_max_threads(threads);
        let mut enc = cfg.job().with_canvas_size(w, h).encoder().unwrap();
        let mut y = 0;
        while y < h {
            let n = chunk.min(h - y);
            let rows = &data[y as usize * stride..(y + n) as usize * stride];
            enc.push_rows_inner(PixelView::new(rows, w, n, stride, &desc).unwrap())
                .unwrap();
            assert!(
                matches!(enc.streaming, Some(super::StreamingMode::Strips(_))),
                "e{effort}: push_rows did not take the strip-streaming path"
            );
            y += n;
        }
        enc.finish_inner().unwrap().data().to_vec()
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn check(
        name: &str,
        data: &[u8],
        w: u32,
        h: u32,
        desc: PixelFormat,
        expect_rgb8: Option<&[u8]>,
    ) {
        use crate::decode::PngDecodeConfig;
        let stride = w as usize * desc.layout().bytes_per_pixel();
        let whole = PixelView::new(data, w, h, stride, &desc).unwrap();
        for effort in [1, 2, 5, 7, 9, 13, 15] {
            // Streaming chooses filters per strip (it can't see the strips
            // to come); the one-shot encode does the same here, and
            // otherwise chooses them over the whole image.
            crate::encoder::compress::TEST_SELECT_PER_STRIP.with(|c| c.set(true));
            let reference = oneshot(effort, whole.clone());
            crate::encoder::compress::TEST_SELECT_PER_STRIP.with(|c| c.set(false));
            for (threads, chunk) in [(1, 1), (1, 7), (1, 64), (1, h), (3, 1), (3, 64), (8, 7)] {
                let got = streamed(threads, effort, data, w, h, desc.clone(), chunk);
                assert!(
                    got == reference,
                    "{name} e{effort} {threads} threads chunk {chunk}: streamed {} bytes != one-shot {} bytes",
                    got.len(),
                    reference.len()
                );
            }
            if let Some(px) = expect_rgb8 {
                let d =
                    crate::decode::decode(&reference, &PngDecodeConfig::default(), None).unwrap();
                assert!(
                    d.pixels
                        .as_view()
                        .to_contiguous_bytes()
                        .expect("native PNG buffer")
                        .into_owned()
                        == px,
                    "{name} e{effort}: pixels"
                );
            }
        }
    }

    // The reference is the one-shot strip encode with per-strip filter
    // choice (the same bytes at any thread count). wasm32 has no strip
    // streaming worker pool, so the test doesn't run there.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn strip_streaming_matches_parallel_oneshot() {
        // 1024 wide RGB8: 3072-byte rows, 700 rows = 4 strips of ~512 KiB.
        let (w, h) = (1024u32, 700u32);
        let rgb = pixels(w as usize, h as usize, 3, 1);
        check("rgb8", &rgb, w, h, PixelFormat::RGB8_SRGB, Some(&rgb));

        // RGBA8 with fully transparent runs: RGB under alpha 0 is zeroed in both.
        let mut rgba = pixels(w as usize, h as usize, 4, 2);
        for (i, px) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            if (i / 97) % 5 == 0 {
                px[3] = 0;
            }
        }
        check("rgba8", &rgba, w, h, PixelFormat::RGBA8_SRGB, None);

        let gray = pixels(2048, 600, 1, 3);
        check(
            "gray8",
            &gray,
            2048,
            600,
            PixelFormat::GRAY8_SRGB,
            Some(&gray),
        );

        // 16-bit input is written big-endian by both paths.
        let rgb16 = pixels(512, 400, 6, 4);
        check("rgb16", &rgb16, 512, 400, PixelFormat::RGB16_SRGB, None);

        // BGRA8 is reordered to RGBA by both paths.
        let bgra = pixels(1024, 300, 4, 5);
        check("bgra8", &bgra, 1024, 300, PixelFormat::BGRA8_SRGB, None);
    }

    /// Every `push_rows` mode writes the same header as the one-shot encoder,
    /// including the config's cICP (effort 0 and 1 dropped it before
    /// `png_write_meta`).
    #[test]
    fn streaming_header_matches_oneshot_with_cicp() {
        let (w, h) = (64u32, 40u32);
        let px = pixels(w as usize, h as usize, 3, 9);
        let desc = PixelFormat::RGB8_SRGB
            .with_primaries(zenpixels::Primaries::Bt2020)
            .unwrap()
            .with_transfer(zenpixels::Transfer::Pq)
            .unwrap();
        let stride = w as usize * 3;
        for effort in [0, 1] {
            let mut cfg = PngEncoderConfig::new()
                .with_compression(Compression::Effort(effort))
                .with_cicp(Some(zencodec::Cicp::BT2100_PQ_RGB));
            // Same color type both ways (the one-shot path would reduce
            // this content).
            cfg.config.downcast = crate::encode::DowncastFlags::none();
            let one = cfg
                .clone()
                .job()
                .encoder()
                .unwrap()
                .encode(PixelView::new(&px, w, h, stride, &desc).unwrap())
                .unwrap();
            use zencodec::encode::{EncodeDeclaration, RowEncoder};
            let mut enc = cfg
                .job()
                .row_encoder(&EncodeDeclaration::new(w, h, desc.clone()))
                .unwrap();
            enc.push_rows(PixelView::new(&px, w, h, stride, &desc).unwrap())
                .unwrap();
            let streamed = enc.finish().unwrap();
            assert!(
                streamed.data() == one.data(),
                "e{effort}: streamed {} bytes != one-shot {} bytes",
                streamed.data().len(),
                one.data().len()
            );
        }
    }

    /// A cancelled encode stops with an error on the caller's thread and on
    /// the worker pool, without hanging.
    #[test]
    fn strip_streaming_honors_cancellation() {
        use enough::{Stop, StopReason};
        struct AlreadyCancelled;
        impl Stop for AlreadyCancelled {
            fn check(&self) -> Result<(), StopReason> {
                Err(StopReason::Cancelled)
            }
        }
        let (w, h) = (1024u32, 700u32);
        let px = pixels(w as usize, h as usize, 3, 11);
        let stride = w as usize * 3;
        for threads in [1, 4] {
            let mut cfg = config(7);
            cfg.config.parallel = threads > 1;
            cfg.config.max_threads = threads;
            use zencodec::encode::{EncodeDeclaration, RowEncoder};
            let res = cfg
                .job()
                .with_pulse(zencodec::how_far::SharedPulse::new(
                    zencodec::how_far::StopOnly::new(AlreadyCancelled),
                ))
                .row_encoder(&EncodeDeclaration::new(w, h, PixelFormat::RGB8_SRGB))
                .and_then(|mut enc| {
                    enc.push_rows(
                        PixelView::new(&px, w, h, stride, &zenpixels::formats::RGB8_SRGB).unwrap(),
                    )?;
                    enc.finish().map(|_| ())
                });
            assert!(
                res.is_err(),
                "{threads} threads: cancelled encode succeeded"
            );
        }
    }

    #[test]
    fn decode_negotiation_preserves_16bit_and_hdr_pq_and_handles_explicit_sdr_narrow() {
        use crate::codec::{decode_conversion_target, negotiate_and_convert};
        use zenpixels::PixelBuf;
        // 1. Unmatched preferred must NOT flatten 16-bit RGBA to DECODE_DESCRIPTORS[0] (RGB8_SRGB).
        assert_eq!(
            decode_conversion_target(
                &PixelFormat::RGBA16_SRGB,
                &[PixelFormat::RGBX8_SRGB],
                zenpixels::SampleClaims::NONE,
            ),
            None
        );

        // 2. [RGBA8_SRGB, RGBA16_SRGB] on 16-bit RGBA preserves 16-bit (no conversion).
        assert_eq!(
            decode_conversion_target(
                &PixelFormat::RGBA16_SRGB,
                &[PixelFormat::RGBA8_SRGB, PixelFormat::RGBA16_SRGB],
                zenpixels::SampleClaims::NONE,
            ),
            None
        );

        // 3. HDR PQ 16-bit refuses explicit 8-bit SDR flattening.
        assert_eq!(
            decode_conversion_target(
                &PixelFormat::RGB16_BT2100_PQ,
                &[PixelFormat::RGB8_SRGB],
                zenpixels::SampleClaims::NONE,
            ),
            None
        );

        // 4. SDR 16-bit RGB with ONLY RGB8_SRGB requested narrows cleanly with rounding.
        assert_eq!(
            decode_conversion_target(
                &PixelFormat::RGB16_SRGB,
                &[PixelFormat::RGB8_SRGB],
                zenpixels::SampleClaims::NONE,
            ),
            Some(PixelFormat::RGB8_SRGB)
        );
        let src =
            PixelBuf::from_typed(vec![32896u16, 0, 65535], 1, 1, PixelFormat::RGB16_SRGB).unwrap();
        let out = negotiate_and_convert(src, &[PixelFormat::RGB8_SRGB]);
        assert_eq!(out.format(), &PixelFormat::RGB8_SRGB);
        assert_eq!(out.row(0), &[128, 0, 255]);
    }
}
