//! Quantizer backend abstraction for palette generation.
//!
//! Provides a [`Quantizer`] trait with implementations for multiple backends:
//! - `ZenquantQuantizer` (feature `quantize`, default) — perceptual quality, metrics, joint optimization
//! - `ImagequantQuantizer` (feature `imagequant`) — libimagequant
//!
//! # Runtime selection
//!
//! All backends implement the same [`Quantizer`] trait, enabling runtime dispatch:
//! ```ignore
//! let quantizer: Box<dyn Quantizer> = match name {
//!     "zenquant" => Box::new(ZenquantQuantizer::default()),
//!     "imagequant" => Box::new(ImagequantQuantizer::default()),
//!     _ => return Err(..),
//! };
//! let output = quantizer.quantize_rgba(pixels, None)?;
//! ```

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use crate::error::PngError;
use how_far::Pulse;
#[allow(unused_imports)]
use whereat::at;
use zenpixels::{AlphaMode, PixelFormat, PixelView, SampleLayout};

/// Output of a single-image quantization.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct QuantizeOutput {
    /// Interpretation of each RGBA palette entry.
    pub format: PixelFormat,
    /// RGBA palette entries (1–256).
    pub palette_rgba: Vec<[u8; 4]>,
    /// Per-pixel palette index (row-major, length = width × height).
    pub indices: Vec<u8>,
    /// MPE quality score (lower = better). Only zenquant provides this.
    pub mpe_score: Option<f32>,
    /// Estimated SSIMULACRA2 score (0–100, higher = better). Only zenquant provides this.
    pub ssim2_estimate: Option<f32>,
    /// Estimated butteraugli distance (lower = better). Only zenquant provides this.
    pub butteraugli_estimate: Option<f32>,
}

/// Output of multi-frame quantization with a shared palette.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct MultiFrameOutput {
    /// Interpretation of each shared RGBA palette entry.
    pub format: PixelFormat,
    /// Shared RGBA palette across all frames.
    pub palette_rgba: Vec<[u8; 4]>,
    /// Per-frame index buffers (parallel to input frames).
    pub frame_indices: Vec<Vec<u8>>,
    /// Per-frame MPE scores. Only zenquant provides these.
    pub mpe_scores: Vec<Option<f32>>,
    /// Per-frame SSIMULACRA2 estimates. Only zenquant provides these.
    pub ssim2_estimates: Vec<Option<f32>>,
    /// Per-frame butteraugli estimates. Only zenquant provides these.
    pub butteraugli_estimates: Vec<Option<f32>>,
}

fn invalid_output() -> whereat::At<PngError> {
    at!(PngError::Internal(
        zencodec::errors::InternalKind::Dependency,
        "quantizer output does not match the input format, dimensions or palette".into()
    ))
}

fn check_indices(
    indices: &[u8],
    pixels: usize,
    colors: usize,
    cancel: &dyn enough::Stop,
) -> crate::error::Result<()> {
    if !(1..=256).contains(&colors) || indices.len() != pixels {
        return Err(invalid_output());
    }
    if colors < 256 {
        for block in indices.chunks(65536) {
            cancel.check().map_err(|e| at!(PngError::from(e)))?;
            if block.iter().any(|&i| usize::from(i) >= colors) {
                return Err(invalid_output());
            }
        }
    }
    Ok(())
}

impl QuantizeOutput {
    /// Construct a palette and row-major indices without quality estimates.
    pub fn new(format: PixelFormat, palette_rgba: Vec<[u8; 4]>, indices: Vec<u8>) -> Self {
        Self {
            format,
            palette_rgba,
            indices,
            mpe_score: None,
            ssim2_estimate: None,
            butteraugli_estimate: None,
        }
    }

    pub(crate) fn validate(
        &self,
        format: &PixelFormat,
        pixels: usize,
        cancel: &dyn enough::Stop,
    ) -> crate::error::Result<()> {
        if &self.format != format {
            return Err(invalid_output());
        }
        check_indices(&self.indices, pixels, self.palette_rgba.len(), cancel)
    }
}

impl MultiFrameOutput {
    /// Construct a shared palette and one index buffer per frame without quality estimates.
    pub fn new(
        format: PixelFormat,
        palette_rgba: Vec<[u8; 4]>,
        frame_indices: Vec<Vec<u8>>,
    ) -> Self {
        let n = frame_indices.len();
        Self {
            format,
            palette_rgba,
            frame_indices,
            mpe_scores: vec![None; n],
            ssim2_estimates: vec![None; n],
            butteraugli_estimates: vec![None; n],
        }
    }

    #[cfg(any(feature = "quantize", feature = "imagequant", feature = "__quantette"))]
    pub(crate) fn validate(
        &self,
        format: &PixelFormat,
        pixels: usize,
        frames: usize,
        cancel: &dyn enough::Stop,
    ) -> crate::error::Result<()> {
        if &self.format != format
            || self.frame_indices.len() != frames
            || self.mpe_scores.len() != frames
            || self.ssim2_estimates.len() != frames
            || self.butteraugli_estimates.len() != frames
        {
            return Err(invalid_output());
        }
        for frame in &self.frame_indices {
            check_indices(frame, pixels, self.palette_rgba.len(), cancel)?;
        }
        Ok(())
    }
}

fn validate_rgba(view: &PixelView<'_>) -> crate::error::Result<()> {
    crate::pixel::require_layout(view.format(), SampleLayout::RGBA8)?;
    if view.format().color().alpha() != AlphaMode::Straight
        || view.width() == 0
        || view.height() == 0
    {
        return Err(at!(PngError::InvalidBuffer(
            "quantization requires nonempty straight RGBA8".into()
        )));
    }
    Ok(())
}

#[cfg(any(feature = "quantize", feature = "imagequant", feature = "__quantette"))]
pub(crate) fn can_score(view: &PixelView<'_>) -> bool {
    view.format() == &PixelFormat::RGBA8_SRGB && view.hdr_ref().is_none()
}

#[cfg(any(feature = "quantize", feature = "imagequant", feature = "__quantette"))]
fn unsupported_palette_color() -> whereat::At<PngError> {
    at!(PngError::InvalidInput(
        "lossy palette quantization requires sRGB RGBA8 without HDR metadata".into()
    ))
}

fn validate_frames<'a>(frames: &'a [PixelView<'_>]) -> crate::error::Result<&'a PixelView<'a>> {
    let first = frames
        .first()
        .ok_or_else(|| at!(PngError::InvalidInput("expected at least one frame".into())))?;
    validate_rgba(first)?;
    if frames.iter().any(|f| {
        f.width() != first.width()
            || f.height() != first.height()
            || f.format() != first.format()
            || f.hdr() != first.hdr()
            || f.orientation() != first.orientation()
            || f.origin() != first.origin()
    }) {
        return Err(at!(PngError::InvalidBuffer(
            "quantization requires a common canvas and format".into()
        )));
    }
    Ok(first)
}

/// A color quantizer that reduces RGBA8 images to ≤256 indexed colors.
///
/// Built-in implementations:
/// - `ZenquantQuantizer` (feature `quantize`, default) — perceptual median-cut, quality metrics, APNG temporal consistency
/// - `ImagequantQuantizer` (feature `imagequant`) — libimagequant, high-quality dithering
pub trait Quantizer: Send + Sync {
    /// Quantize RGBA8 pixels to a palette + index map.
    ///
    /// Strided views are accepted. Palette entries use the input color space.
    /// Built-in lossy backends require sRGB without HDR metadata. The zenquant
    /// backend can also return a byte-exact single-frame palette in other spaces.
    /// Poll the supplied pulse throughout long operations and preserve the first
    /// stop reason. Pass None when no progress or cancellation is needed.
    fn quantize_rgba(
        &self,
        view: PixelView<'_>,
        pulse: Option<&dyn Pulse>,
    ) -> crate::error::Result<QuantizeOutput>;

    /// Quantize multiple frames with a shared palette (for APNG).
    ///
    /// Frames must share dimensions, orientation, origin, HDR metadata
    /// and a straight RGBA8 format.
    ///
    /// Default implementation concatenates all frames vertically, quantizes as
    /// one image, then splits indices per frame. Backends with native multi-frame
    /// support (zenquant) override this for temporal consistency.
    fn quantize_multi_frame(
        &self,
        frames: &[PixelView<'_>],
        pulse: Option<&dyn Pulse>,
    ) -> crate::error::Result<MultiFrameOutput> {
        let active = pulse.unwrap_or(&how_far::NoPulse);
        active.check().map_err(|e| at!(PngError::from(e)))?;
        let first = validate_frames(frames)?;
        let pixels_per_frame = first.tight_byte_len() / 4;
        let height = u32::try_from(frames.len())
            .ok()
            .and_then(|n| n.checked_mul(first.height()))
            .ok_or_else(|| {
                at!(PngError::InvalidInput(
                    "combined frame height overflow".into()
                ))
            })?;
        let mut concat = Vec::new();
        concat
            .try_reserve_exact(
                first
                    .tight_byte_len()
                    .checked_mul(frames.len())
                    .ok_or_else(|| at!(PngError::OutOfMemory("frame size overflow".into())))?,
            )
            .map_err(|e| at!(PngError::OutOfMemory(e.to_string())))?;
        for frame in frames {
            for row in frame.rows() {
                active.check().map_err(|e| at!(PngError::from(e)))?;
                concat.extend_from_slice(row);
            }
        }
        let view = PixelView::from_bytes(&concat, first.width(), height, first.format())
            .map_err(crate::error::invalid_buffer)?;
        let view = view
            .with_hdr(first.hdr())
            .with_orientation(first.orientation());
        let view = match first.origin() {
            Some(origin) => view.with_origin(origin),
            None => view,
        };
        let result = self.quantize_rgba(view, pulse)?;
        result.validate(first.format(), concat.len() / 4, active)?;
        let n = frames.len();
        let mut frame_indices = Vec::with_capacity(n);
        for i in 0..n {
            active.check().map_err(|e| at!(PngError::from(e)))?;
            let start = i * pixels_per_frame;
            frame_indices.push(result.indices[start..start + pixels_per_frame].to_vec());
        }
        Ok(MultiFrameOutput::new(
            result.format,
            result.palette_rgba,
            frame_indices,
        ))
    }

    /// Return a version of this quantizer with quality metric computation enabled.
    ///
    /// Called by [`EncodeRequest::encode_auto`](crate::EncodeRequest::encode_auto)
    /// and [`EncodeRequest::encode_apng_auto`](crate::EncodeRequest::encode_apng_auto)
    /// when the quality gate requires metrics (`MaxMpe`, `MinSsim2`).
    ///
    /// Backends that support quality metrics (zenquant) should return a copy
    /// with metrics enabled. Returns `None` if not supported (default).
    fn with_quality_metrics(&self) -> Option<Box<dyn Quantizer>> {
        None
    }

    /// Return a copy with per-frame quality metric computation disabled,
    /// allowing multi-frame temporal remappers to run without extra metric
    /// passes when callers do not inspect `mpe_scores` / `ssim2_estimates`.
    fn without_quality_metrics(&self) -> Option<Box<dyn Quantizer>> {
        None
    }

    /// Backend name for diagnostics and logging.
    fn name(&self) -> &str;
}

/// Create a default quantizer (zenquant if available, else first enabled backend).
///
/// Quality metrics are enabled for zenquant (needed for [`crate::QualityGate::MaxMpe`] / [`crate::QualityGate::MinSsim2`]).
#[cfg(any(feature = "quantize", feature = "imagequant", feature = "__quantette"))]
pub fn default_quantizer() -> Box<dyn Quantizer> {
    #[cfg(feature = "quantize")]
    {
        Box::new(ZenquantQuantizer::new().with_compute_quality_metric(true))
    }
    #[cfg(all(not(feature = "quantize"), feature = "imagequant"))]
    {
        Box::new(ImagequantQuantizer::default())
    }
    #[cfg(all(
        not(feature = "quantize"),
        not(feature = "imagequant"),
        feature = "__quantette"
    ))]
    {
        Box::new(QuantetteQuantizer::default())
    }
}

// ── Zenquant backend ──────────────────────────────────────────────

#[cfg(feature = "quantize")]
pub(crate) fn map_zenquant_error(e: zenquant::QuantizeError) -> PngError {
    match e {
        zenquant::QuantizeError::ZeroDimension | zenquant::QuantizeError::InvalidMaxColors(_) => {
            PngError::InvalidInput(e.to_string())
        }
        zenquant::QuantizeError::DimensionMismatch { .. } => PngError::InvalidBuffer(e.to_string()),
        zenquant::QuantizeError::Cancelled(reason) => PngError::Stopped(reason),
        zenquant::QuantizeError::TooManyPixels { pixels, max } => {
            PngError::LimitExceeded(zencodec::LimitExceeded::Pixels {
                actual: pixels as u64,
                max: max as u64,
            })
        }
        other => PngError::Quantize(other.to_string()),
    }
}

#[cfg(feature = "quantize")]
pub use self::zenquant_backend::ZenquantQuantizer;

#[cfg(feature = "quantize")]
mod zenquant_backend {
    use super::*;
    use crate::types::QuantizeQuality;

    /// zenquant quantizer — perceptual median-cut with dithering and quality metrics.
    ///
    /// Supports joint optimization (feature `joint`) and native multi-frame APNG
    /// palette building with temporal consistency.
    #[derive(Debug, Clone)]
    pub struct ZenquantQuantizer {
        quality: QuantizeQuality,
        max_colors: u16,
        compute_quality_metric: bool,
        temporal_tolerance: Option<f32>,
        #[cfg(feature = "joint")]
        joint_optimization: bool,
    }

    impl Default for ZenquantQuantizer {
        fn default() -> Self {
            Self::new()
        }
    }

    impl ZenquantQuantizer {
        /// Create with default PNG-tuned settings.
        #[must_use]
        pub const fn new() -> Self {
            Self {
                quality: QuantizeQuality::Balanced,
                max_colors: 256,
                compute_quality_metric: false,
                temporal_tolerance: None,
                #[cfg(feature = "joint")]
                joint_optimization: false,
            }
        }

        /// Set quality preset (`Fast`, `Balanced`, `Best`).
        #[must_use]
        pub const fn with_quality(mut self, quality: QuantizeQuality) -> Self {
            self.quality = quality;
            self
        }

        /// Set maximum palette colors (`2..=256`).
        #[must_use]
        pub const fn with_max_colors(mut self, max_colors: u16) -> Self {
            self.max_colors = max_colors;
            self
        }

        /// Enable quality metric computation (MPE, SSIM2, butteraugli estimates).
        ///
        /// Required for [`crate::QualityGate::MaxMpe`] and [`crate::QualityGate::MinSsim2`].
        #[must_use]
        pub const fn with_compute_quality_metric(mut self, compute: bool) -> Self {
            self.compute_quality_metric = compute;
            self
        }

        /// Set OKLab temporal-lock tolerance for multi-frame APNG remapping.
        ///
        /// Default (`None`) uses zenquant's default (`0.005` OKLab), locking static and
        /// near-static pixels to eliminate dither shimmer and maximize `APNG_BLEND_OP_OVER`
        /// compression.
        #[must_use]
        pub const fn with_temporal_tolerance(mut self, tolerance: f32) -> Self {
            self.temporal_tolerance = Some(tolerance);
            self
        }

        /// Enable or disable PNG joint palette/filter optimization (feature `joint`).
        #[cfg(feature = "joint")]
        #[must_use]
        pub const fn with_joint_optimization(mut self, enabled: bool) -> Self {
            self.joint_optimization = enabled;
            self
        }

        /// Configured quality preset.
        #[inline]
        #[must_use]
        pub const fn quality(&self) -> QuantizeQuality {
            self.quality
        }

        /// Configured maximum palette colors.
        #[inline]
        #[must_use]
        pub const fn max_colors(&self) -> u16 {
            self.max_colors
        }

        /// Whether quality metric computation is enabled.
        #[inline]
        #[must_use]
        pub const fn compute_quality_metric(&self) -> bool {
            self.compute_quality_metric
        }

        /// Configured temporal-lock tolerance, if explicitly set.
        #[inline]
        #[must_use]
        pub const fn temporal_tolerance(&self) -> Option<f32> {
            self.temporal_tolerance
        }

        /// Whether joint optimization is enabled.
        #[cfg(feature = "joint")]
        #[inline]
        #[must_use]
        pub const fn joint_optimization(&self) -> bool {
            self.joint_optimization
        }

        fn build_config(&self) -> zenquant::QuantizeConfig {
            #[cfg(feature = "joint")]
            let format = if self.joint_optimization {
                zenquant::OutputFormat::PngJoint
            } else {
                zenquant::OutputFormat::Png
            };
            #[cfg(not(feature = "joint"))]
            let format = zenquant::OutputFormat::Png;

            let q = match self.quality {
                QuantizeQuality::Fast => zenquant::Quality::Fast,
                QuantizeQuality::Balanced => zenquant::Quality::Balanced,
                QuantizeQuality::Best => zenquant::Quality::Best,
            };
            zenquant::QuantizeConfig::new(format)
                .with_quality(q)
                .with_max_colors(self.max_colors.into())
                .with_compute_quality_metric(self.compute_quality_metric)
        }
    }

    impl Quantizer for ZenquantQuantizer {
        fn quantize_rgba(
            &self,
            view: zenpixels::PixelView<'_>,
            pulse: Option<&dyn Pulse>,
        ) -> crate::error::Result<QuantizeOutput> {
            let active = pulse.unwrap_or(&how_far::NoPulse);
            active.check().map_err(|e| at!(PngError::from(e)))?;
            validate_rgba(&view)?;
            let (width, height) = (view.width() as usize, view.height() as usize);
            let storage = crate::encode::packed_bytes(&view, active)?;
            let pixels: &[[u8; 4]] = bytemuck::cast_slice(&storage);
            let rgba: &[zenquant::RGBA<u8>] = bytemuck::cast_slice(pixels);
            let config = self.build_config();
            let result = zenquant::quantize_rgba_with_stop(rgba, width, height, &config, active)
                .map_err(|e| {
                    e.map_error(map_zenquant_error)
                        .at()
                        .at_crate(crate::at_crate_info())
                })?;
            active.check().map_err(|e| at!(PngError::from(e)))?;
            // Keep exact non-sRGB palettes, including the configured color
            // and pixel limits enforced by zenquant. Never accept a lossy
            // mapping or its sRGB-only estimates for another color space.
            if !can_score(&view) {
                if pixels.len() != result.indices().len() {
                    return Err(invalid_output());
                }
                for (src, indices) in pixels.chunks(4096).zip(result.indices().chunks(4096)) {
                    active.check().map_err(|e| at!(PngError::from(e)))?;
                    if src
                        .iter()
                        .zip(indices)
                        .any(|(p, &i)| result.palette_rgba().get(i as usize) != Some(p))
                    {
                        return Err(unsupported_palette_color());
                    }
                }
                return Ok(QuantizeOutput::new(
                    view.format().clone(),
                    result.palette_rgba().to_vec(),
                    result.indices().to_vec(),
                ));
            }
            Ok(QuantizeOutput {
                format: view.format().clone(),
                palette_rgba: result.palette_rgba().to_vec(),
                indices: result.indices().to_vec(),
                mpe_score: result.mpe_score(),
                ssim2_estimate: result.ssimulacra2_estimate(),
                butteraugli_estimate: result.butteraugli_estimate(),
            })
        }

        fn quantize_multi_frame(
            &self,
            frames: &[PixelView<'_>],
            pulse: Option<&dyn Pulse>,
        ) -> crate::error::Result<MultiFrameOutput> {
            use imgref::ImgRef;

            let active = pulse.unwrap_or(&how_far::NoPulse);
            active.check().map_err(|e| at!(PngError::from(e)))?;
            let first = validate_frames(frames)?;
            if !can_score(first) {
                return Err(unsupported_palette_color());
            }
            let (width, height) = (first.width() as usize, first.height() as usize);
            let storage = frames
                .iter()
                .map(|view| crate::encode::packed_bytes(view, active))
                .collect::<crate::error::Result<Vec<_>>>()?;
            let frames: Vec<&[zenquant::RGBA<u8>]> = storage
                .iter()
                .map(|f| bytemuck::cast_slice(f.as_ref()))
                .collect();
            let mut frame_refs: Vec<_> = frames
                .iter()
                .map(|&f| ImgRef::new(f, width, height))
                .collect();

            // Reserve a transparent palette entry on multi-frame APNGs even when
            // all source frames are opaque so `optimize_apng_indexed` can use
            // `APNG_BLEND_OP_OVER` to mask unchanged pixels inside dirty regions.
            // `OutputFormat::Png` places the transparent entry at index 0 (1-byte tRNS).
            let transparent_marker = [zenquant::RGBA::new(0, 0, 0, 0)];
            if frames.len() > 1 && !frame_refs.is_empty() {
                frame_refs.push(ImgRef::new(&transparent_marker, 1, 1));
            }

            let config = self.build_config();
            let palette_result =
                zenquant::build_palette_rgba_with_stop(&frame_refs, &config, active).map_err(
                    |e| {
                        e.map_error(map_zenquant_error)
                            .at()
                            .at_crate(crate::at_crate_info())
                    },
                )?;
            let palette_rgba = palette_result.palette_rgba().to_vec();

            let mut frame_indices = Vec::with_capacity(frames.len());
            let mut mpe_scores = Vec::with_capacity(frames.len());
            let mut ssim2_estimates = Vec::with_capacity(frames.len());
            let mut butteraugli_estimates = Vec::with_capacity(frames.len());

            if self.compute_quality_metric {
                for &pixels in &frames {
                    let remap_result = palette_result
                        .remap_rgba_with_stop(pixels, width, height, &config, active)
                        .map_err(|e| {
                            e.map_error(map_zenquant_error)
                                .at()
                                .at_crate(crate::at_crate_info())
                        })?;
                    mpe_scores.push(remap_result.mpe_score());
                    ssim2_estimates.push(remap_result.ssimulacra2_estimate());
                    butteraugli_estimates.push(remap_result.butteraugli_estimate());
                    frame_indices.push(remap_result.indices().to_vec());
                }
            } else {
                let mut remapper = palette_result.temporal_remapper(&config);
                if let Some(tol) = self.temporal_tolerance {
                    remapper = remapper.with_tolerance(tol);
                }
                for &pixels in &frames {
                    let indices = remapper
                        .remap_rgba_with_stop(pixels, width, height, active)
                        .map_err(|e| {
                            e.map_error(map_zenquant_error)
                                .at()
                                .at_crate(crate::at_crate_info())
                        })?;
                    frame_indices.push(indices);
                    mpe_scores.push(None);
                    ssim2_estimates.push(None);
                    butteraugli_estimates.push(None);
                }
            }

            active.check().map_err(|e| at!(PngError::from(e)))?;
            Ok(MultiFrameOutput {
                format: first.format().clone(),
                palette_rgba,
                frame_indices,
                mpe_scores,
                ssim2_estimates,
                butteraugli_estimates,
            })
        }

        fn with_quality_metrics(&self) -> Option<Box<dyn Quantizer>> {
            Some(Box::new(self.clone().with_compute_quality_metric(true)))
        }

        fn without_quality_metrics(&self) -> Option<Box<dyn Quantizer>> {
            Some(Box::new(self.clone().with_compute_quality_metric(false)))
        }

        fn name(&self) -> &str {
            "zenquant"
        }
    }
}

// ── Imagequant backend ────────────────────────────────────────────

#[cfg(feature = "imagequant")]
pub use self::imagequant_backend::ImagequantQuantizer;

#[cfg(feature = "imagequant")]
mod imagequant_backend {
    use super::*;

    /// imagequant quantizer — libimagequant with high-quality dithering.
    ///
    /// Pure Rust port of pngquant's quantization engine.
    #[derive(Debug, Clone)]
    pub struct ImagequantQuantizer {
        speed: i32,
        max_quality: u8,
        dithering: f32,
        max_colors: u16,
    }

    impl Default for ImagequantQuantizer {
        fn default() -> Self {
            Self::new()
        }
    }

    impl ImagequantQuantizer {
        /// Create with default settings (`speed = 4`, `max_quality = 100`, `dithering = 1.0`, `max_colors = 256`).
        #[must_use]
        pub const fn new() -> Self {
            Self {
                speed: 4,
                max_quality: 100,
                dithering: 1.0,
                max_colors: 256,
            }
        }

        /// Set processing speed (`1` = slowest/best, `10` = fastest).
        #[must_use]
        pub const fn with_speed(mut self, speed: i32) -> Self {
            self.speed = speed;
            self
        }

        /// Set maximum quality (`0..=100`).
        #[must_use]
        pub const fn with_max_quality(mut self, q: u8) -> Self {
            self.max_quality = q;
            self
        }

        /// Set dithering level (`0.0` = none, `1.0` = full).
        #[must_use]
        pub const fn with_dithering(mut self, d: f32) -> Self {
            self.dithering = d;
            self
        }

        /// Set maximum palette colors (`2..=256`).
        #[must_use]
        pub const fn with_max_colors(mut self, n: u16) -> Self {
            self.max_colors = n;
            self
        }

        /// Processing speed (`1..=10`).
        #[inline]
        #[must_use]
        pub const fn speed(&self) -> i32 {
            self.speed
        }

        /// Maximum quality (`0..=100`).
        #[inline]
        #[must_use]
        pub const fn max_quality(&self) -> u8 {
            self.max_quality
        }

        /// Dithering level (`0.0..=1.0`).
        #[inline]
        #[must_use]
        pub const fn dithering(&self) -> f32 {
            self.dithering
        }

        /// Maximum palette colors (`2..=256`).
        #[inline]
        #[must_use]
        pub const fn max_colors(&self) -> u16 {
            self.max_colors
        }
    }

    // The backend owns its callbacks. A borrowed stop can only be polled
    // outside these calls. Keep the first failure even for a one-shot stop.
    #[derive(Clone)]
    struct Callback {
        pulse: how_far::SharedPulse,
        reason: alloc::sync::Arc<std::sync::OnceLock<enough::StopReason>>,
    }

    impl Callback {
        fn poll(&self, _: f32) -> imagequant::ControlFlow {
            use enough::Stop;
            if self.reason.get().is_some() {
                return imagequant::ControlFlow::Break;
            }
            match self.pulse.check() {
                Ok(()) => imagequant::ControlFlow::Continue,
                Err(reason) => {
                    self.reason.get_or_init(|| reason);
                    imagequant::ControlFlow::Break
                }
            }
        }
    }

    impl Quantizer for ImagequantQuantizer {
        fn quantize_rgba(
            &self,
            view: zenpixels::PixelView<'_>,
            pulse: Option<&dyn Pulse>,
        ) -> crate::error::Result<QuantizeOutput> {
            let active = pulse.unwrap_or(&how_far::NoPulse);
            active.check().map_err(|e| at!(PngError::from(e)))?;
            validate_rgba(&view)?;
            if !can_score(&view) {
                return Err(unsupported_palette_color());
            }
            let (width, height) = (view.width() as usize, view.height() as usize);
            let storage = crate::encode::packed_bytes(&view, active)?;
            let pixels: &[[u8; 4]] = bytemuck::cast_slice(&storage);
            let mut attr = imagequant::Attributes::new();
            let callback = active
                .may_stop()
                .then(|| active.share().ok())
                .flatten()
                .map(|pulse| Callback {
                    pulse,
                    reason: Default::default(),
                });
            if let Some(cb) = callback.clone() {
                attr.set_progress_callback(move |progress| cb.poll(progress));
            }
            let check = || {
                if let Some(reason) = callback.as_ref().and_then(|cb| cb.reason.get()) {
                    return Err(at!(PngError::from(*reason)));
                }
                active.check().map_err(|e| at!(PngError::from(e)))
            };
            attr.set_quality(0, self.max_quality)
                .map_err(|e| at!(PngError::InvalidInput(format!("imagequant quality: {e}"))))?;
            attr.set_speed(self.speed)
                .map_err(|e| at!(PngError::InvalidInput(format!("imagequant speed: {e}"))))?;
            attr.set_max_colors(self.max_colors as u32).map_err(|e| {
                at!(PngError::InvalidInput(format!(
                    "imagequant max_colors: {e}"
                )))
            })?;

            let mut rgba_pixels = Vec::new();
            rgba_pixels
                .try_reserve_exact(pixels.len())
                .map_err(|e| at!(PngError::OutOfMemory(e.to_string())))?;
            for chunk in pixels.chunks(4096) {
                check()?;
                rgba_pixels.extend(
                    chunk
                        .iter()
                        .map(|p| imagequant::RGBA::new(p[0], p[1], p[2], p[3])),
                );
            }

            // Pixel buffer / dimensions mismatch (rgba_pixels.len() vs width*height).
            let mut img = attr
                .new_image(rgba_pixels, width, height, 0.0)
                .map_err(|e| at!(PngError::InvalidBuffer(format!("imagequant image: {e}"))))?;
            // The quantization algorithm itself failing, not a caller-supplied
            // parameter or buffer — an unclassified imagequant-side failure.
            check()?;
            let quantized = attr.quantize(&mut img);
            check()?;
            let mut result = quantized.map_err(|e| {
                at!(PngError::Internal(
                    zencodec::errors::InternalKind::Dependency,
                    format!("imagequant quantize: {e}"),
                ))
            })?;
            result
                .set_dithering_level(self.dithering)
                .map_err(|e| at!(PngError::InvalidInput(format!("imagequant dithering: {e}"))))?;

            if let Some(cb) = callback.clone() {
                result.set_progress_callback(move |progress| cb.poll(progress));
            }
            let remapped = result.remapped(&mut img);
            check()?;
            let (palette, indices) = remapped.map_err(|e| {
                at!(PngError::Internal(
                    zencodec::errors::InternalKind::Dependency,
                    format!("imagequant remap: {e}"),
                ))
            })?;

            let palette_rgba: Vec<[u8; 4]> = palette.iter().map(|c| [c.r, c.g, c.b, c.a]).collect();

            active.check().map_err(|e| at!(PngError::from(e)))?;
            Ok(QuantizeOutput {
                format: view.format().clone(),
                palette_rgba,
                indices,
                mpe_score: None,
                ssim2_estimate: None,
                butteraugli_estimate: None,
            })
        }

        fn name(&self) -> &str {
            "imagequant"
        }
    }
}

// ── Quantette backend (hidden / experimental) ─────────────────────

#[cfg(feature = "__quantette")]
#[doc(hidden)]
pub use self::quantette_backend::QuantetteQuantizer;

#[cfg(feature = "__quantette")]
mod quantette_backend {
    use super::*;

    /// quantette quantizer — fast k-means or Wu quantization.
    ///
    /// Operates on opaque sRGB colors only; images containing any pixel with
    /// `alpha != 255` are rejected with an error.
    #[doc(hidden)]
    #[derive(Debug, Clone)]
    pub struct QuantetteQuantizer {
        kmeans: bool,
        dithering: bool,
        max_colors: u16,
        sampling_factor: f32,
    }

    impl Default for QuantetteQuantizer {
        fn default() -> Self {
            Self::new()
        }
    }

    impl QuantetteQuantizer {
        /// Create with default settings.
        #[must_use]
        pub const fn new() -> Self {
            Self {
                kmeans: true,
                dithering: true,
                max_colors: 256,
                sampling_factor: 1.0,
            }
        }

        #[must_use]
        pub const fn with_kmeans(mut self, kmeans: bool) -> Self {
            self.kmeans = kmeans;
            self
        }

        #[must_use]
        pub const fn with_dithering(mut self, dithering: bool) -> Self {
            self.dithering = dithering;
            self
        }

        #[must_use]
        pub const fn with_max_colors(mut self, n: u16) -> Self {
            self.max_colors = n;
            self
        }

        #[must_use]
        pub const fn with_sampling_factor(mut self, f: f32) -> Self {
            self.sampling_factor = f;
            self
        }

        #[inline]
        #[must_use]
        pub const fn kmeans(&self) -> bool {
            self.kmeans
        }

        #[inline]
        #[must_use]
        pub const fn dithering(&self) -> bool {
            self.dithering
        }

        #[inline]
        #[must_use]
        pub const fn max_colors(&self) -> u16 {
            self.max_colors
        }

        #[inline]
        #[must_use]
        pub const fn sampling_factor(&self) -> f32 {
            self.sampling_factor
        }
    }

    impl Quantizer for QuantetteQuantizer {
        fn quantize_rgba(
            &self,
            view: zenpixels::PixelView<'_>,
            pulse: Option<&dyn Pulse>,
        ) -> crate::error::Result<QuantizeOutput> {
            let active = pulse.unwrap_or(&how_far::NoPulse);
            active.check().map_err(|e| at!(PngError::from(e)))?;
            validate_rgba(&view)?;
            if !can_score(&view) {
                return Err(unsupported_palette_color());
            }
            let (width, height) = (view.width() as usize, view.height() as usize);
            let storage = crate::encode::packed_bytes(&view, active)?;
            let pixels: &[[u8; 4]] = bytemuck::cast_slice(&storage);
            use quantette::deps::palette::Srgb;
            use quantette::{ImageBuf, Pipeline, QuantizeMethod};

            // Quantette only supports opaque RGB.
            let mut srgb_pixels = Vec::new();
            srgb_pixels
                .try_reserve_exact(pixels.len())
                .map_err(|e| at!(PngError::OutOfMemory(e.to_string())))?;
            for chunk in pixels.chunks(4096) {
                active.check().map_err(|e| at!(PngError::from(e)))?;
                if chunk.iter().any(|p| p[3] != 255) {
                    return Err(at!(PngError::InvalidInput(
                        "quantette cannot preserve transparency".into()
                    )));
                }
                srgb_pixels.extend(chunk.iter().map(|p| Srgb::new(p[0], p[1], p[2])));
            }

            // Pixel buffer / dimensions mismatch (srgb_pixels.len() vs width*height).
            let image = ImageBuf::new(width as u32, height as u32, srgb_pixels)
                .map_err(|e| at!(PngError::InvalidBuffer(format!("quantette image: {e}"))))?;

            let method = if self.kmeans {
                use quantette::kmeans::KmeansOptions;
                QuantizeMethod::Kmeans(KmeansOptions::new().sampling_factor(self.sampling_factor))
            } else {
                QuantizeMethod::Wu
            };

            let palette_size = self
                .max_colors
                .try_into()
                .map_err(|_| at!(PngError::InvalidInput("max_colors out of range".into())))?;

            let mut pipeline = Pipeline::new()
                .palette_size(palette_size)
                .quantize_method(method);

            if self.dithering {
                use quantette::dither::FloydSteinberg;
                pipeline = pipeline.ditherer(Some(FloydSteinberg::new()));
            }

            active.check().map_err(|e| at!(PngError::from(e)))?;
            let indexed = pipeline
                .input_image(image.as_ref())
                .output_srgb8_indexed_image();

            active.check().map_err(|e| at!(PngError::from(e)))?;
            // Add alpha=255 to all palette entries (quantette doesn't handle alpha)
            let palette_rgba: Vec<[u8; 4]> = indexed
                .palette()
                .iter()
                .map(|c| [c.red, c.green, c.blue, 255])
                .collect();
            let indices = indexed.indices().to_vec();

            active.check().map_err(|e| at!(PngError::from(e)))?;
            Ok(QuantizeOutput {
                format: view.format().clone(),
                palette_rgba,
                indices,
                mpe_score: None,
                ssim2_estimate: None,
                butteraugli_estimate: None,
            })
        }

        fn name(&self) -> &str {
            "quantette"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── default_quantizer ──────────────────────────────────────────

    #[cfg(any(feature = "quantize", feature = "imagequant", feature = "__quantette"))]
    #[test]
    fn default_quantizer_works() {
        let q = default_quantizer();
        assert!(!q.name().is_empty());
    }

    // ── Quantizer trait: with_quality_metrics default impl ──────────

    fn test_view(px: &[[u8; 4]], w: usize, h: usize) -> zenpixels::PixelView<'_> {
        zenpixels::PixelView::from_bytes(
            bytemuck::cast_slice(px),
            w as u32,
            h as u32,
            zenpixels::PixelFormat::RGBA8_SRGB,
        )
        .unwrap()
    }
    struct DummyQuantizer;
    impl Quantizer for DummyQuantizer {
        fn quantize_rgba(
            &self,
            view: zenpixels::PixelView<'_>,
            pulse: Option<&dyn Pulse>,
        ) -> crate::error::Result<QuantizeOutput> {
            pulse
                .unwrap_or(&how_far::NoPulse)
                .check()
                .map_err(|e| at!(PngError::from(e)))?;
            Ok(QuantizeOutput {
                format: view.format().clone(),
                palette_rgba: vec![[0, 0, 0, 255], [255, 255, 255, 255]],
                indices: vec![0; view.tight_byte_len() / 4],
                mpe_score: None,
                ssim2_estimate: None,
                butteraugli_estimate: None,
            })
        }
        fn name(&self) -> &str {
            "dummy"
        }
    }

    #[test]
    fn default_with_quality_metrics_returns_none() {
        let q = DummyQuantizer;
        assert!(q.with_quality_metrics().is_none());
    }

    #[test]
    fn default_quantize_multi_frame_splits_correctly() {
        let q = DummyQuantizer;
        let frame0: Vec<[u8; 4]> = vec![[255, 0, 0, 255]; 4];
        let frame1: Vec<[u8; 4]> = vec![[0, 255, 0, 255]; 4];
        let frames = [test_view(&frame0, 2, 2), test_view(&frame1, 2, 2)];
        let result = q.quantize_multi_frame(&frames, None).unwrap();
        assert_eq!(result.frame_indices.len(), 2);
        assert_eq!(result.frame_indices[0].len(), 4);
        assert_eq!(result.frame_indices[1].len(), 4);
        assert_eq!(result.palette_rgba.len(), 2);
        assert_eq!(result.mpe_scores, vec![None, None]);
        assert_eq!(result.ssim2_estimates, vec![None, None]);
    }

    #[test]
    fn default_quantize_multi_frame_rejects_short_frame() {
        let q = DummyQuantizer;
        let frame0: Vec<[u8; 4]> = vec![[255, 0, 0, 255]; 2]; // too short for 2x2
        let result = zenpixels::PixelView::from_bytes(
            bytemuck::cast_slice(&frame0),
            2,
            2,
            zenpixels::PixelFormat::RGBA8_SRGB,
        );
        assert!(result.is_err());
        let result = q.quantize_multi_frame(
            &[test_view(&[[0; 4]; 4], 2, 2), test_view(&frame0, 1, 2)],
            None,
        );
        assert!(result.is_err());
    }

    // ── ZenquantQuantizer ──────────────────────────────────────────

    #[cfg(feature = "quantize")]
    #[test]
    fn zenquant_basic_quantize() {
        let q = ZenquantQuantizer::new();
        assert_eq!(q.name(), "zenquant");
        let pixels: Vec<[u8; 4]> = (0..64)
            .map(|i| [(i * 4) as u8, (i * 3) as u8, (i * 2) as u8, 255])
            .collect();
        let result = q.quantize_rgba(test_view(&pixels, 8, 8), None).unwrap();
        assert!(!result.palette_rgba.is_empty());
        assert!(result.palette_rgba.len() <= 256);
        assert_eq!(result.indices.len(), 64);
    }

    #[cfg(feature = "quantize")]
    #[test]
    fn zenquant_with_quality_metrics() {
        let q = ZenquantQuantizer::new();
        let q2 = q.with_quality_metrics();
        assert!(q2.is_some(), "zenquant should support quality metrics");
        let q2 = q2.unwrap();
        assert_eq!(q2.name(), "zenquant");
    }

    #[cfg(feature = "quantize")]
    #[test]
    fn zenquant_multi_frame() {
        let q = ZenquantQuantizer::new();
        let frame0: Vec<[u8; 4]> = vec![[255, 0, 0, 255]; 16];
        let frame1: Vec<[u8; 4]> = vec![[0, 255, 0, 255]; 16];
        let frames = [test_view(&frame0, 4, 4), test_view(&frame1, 4, 4)];
        let result = q.quantize_multi_frame(&frames, None).unwrap();
        assert_eq!(result.frame_indices.len(), 2);
        assert_eq!(result.frame_indices[0].len(), 16);
    }

    #[cfg(feature = "quantize")]
    #[test]
    fn zenquant_builder_methods() {
        let q = ZenquantQuantizer::new()
            .with_max_colors(64)
            .with_compute_quality_metric(true);
        let pixels: Vec<[u8; 4]> = (0..16).map(|i| [(i * 16) as u8, 0, 0, 255]).collect();
        let result = q.quantize_rgba(test_view(&pixels, 4, 4), None).unwrap();
        assert!(result.palette_rgba.len() <= 64);
        // Quality metrics should be present
        assert!(result.mpe_score.is_some());
    }

    #[cfg(feature = "quantize")]
    #[test]
    fn zenquant_builder_accessors() {
        let q = ZenquantQuantizer::new()
            .with_quality(crate::QuantizeQuality::Best)
            .with_max_colors(128)
            .with_compute_quality_metric(true)
            .with_temporal_tolerance(0.01);
        assert_eq!(q.quality(), crate::QuantizeQuality::Best);
        assert_eq!(q.max_colors(), 128);
        assert!(q.compute_quality_metric());
        assert_eq!(q.temporal_tolerance(), Some(0.01));
    }

    #[cfg(feature = "quantize")]
    #[test]
    fn zenquant_multi_frame_locks_static_dithered_region_and_reserves_transparent() {
        let (w, h) = (64usize, 64usize);
        let make = |box_y: usize| -> Vec<[u8; 4]> {
            let mut px = Vec::with_capacity(w * h);
            for y in 0..h {
                for x in 0..w {
                    if x < 12 && y >= box_y && y < box_y + 12 {
                        px.push([250, 220, 40, 255]);
                    } else {
                        px.push([(40 + x * 2) as u8, (60 + y * 2) as u8, 140, 255]);
                    }
                }
            }
            px
        };
        let f0 = make(4);
        let f1 = make(28);
        let q = ZenquantQuantizer::new().with_max_colors(16);
        let out = q
            .quantize_multi_frame(&[test_view(&f0, w, h), test_view(&f1, w, h)], None)
            .unwrap();

        assert!(
            out.palette_rgba.iter().any(|e| e[3] == 0),
            "multi-frame opaque APNG must reserve a transparent entry for BLEND_OVER"
        );
        let mut flipped = 0usize;
        for y in 0..h {
            for x in 16..w {
                if out.frame_indices[0][y * w + x] != out.frame_indices[1][y * w + x] {
                    flipped += 1;
                }
            }
        }
        assert_eq!(
            flipped, 0,
            "static dithered background must lock with zero shimmer"
        );
    }
}
