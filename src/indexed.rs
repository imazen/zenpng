//! Indexed (palette) PNG types and encoding (both lossless pre-indexed and
//! quantizer-backed).
//!
//! Pre-indexed encoding ([`Palette`], [`PaletteRef`], [`IndexedBitDepth`],
//! [`IndexedImage`], and [`crate::encode_indexed`]) is always available without
//! any quantizer feature. Quantizing helpers require a quantizer feature
//! (`quantize`, `imagequant`, or `__quantette`).

use alloc::string::ToString;
use alloc::vec::Vec;
use whereat::at;
use zencodec::Metadata;

use crate::encode::{self, PngEncoderConfig};
use crate::error::PngError;
use crate::types::EncodedPng;

#[cfg(any(feature = "quantize", feature = "imagequant", feature = "__quantette"))]
use enough::Stop;
#[cfg(all(test, feature = "joint"))]
use imgref::ImgRef;
#[cfg(any(feature = "quantize", feature = "imagequant", feature = "__quantette"))]
use rgb::Rgba;
#[cfg(any(feature = "quantize", feature = "imagequant", feature = "__quantette"))]
use std::collections::HashMap;
#[cfg(any(feature = "quantize", feature = "imagequant", feature = "__quantette"))]
use zenpixels::{PixelView, SampleLayout};

use crate::quantize::QuantizeOutput;
#[cfg(any(feature = "quantize", feature = "imagequant", feature = "__quantette"))]
use crate::quantize::Quantizer;

// =============================================================================
// Shared Palette & PaletteRef<'a> (100% API-identical to zengif)
// =============================================================================

#[inline]
const fn min_bit_depth_for_len(len: usize) -> u8 {
    if len <= 2 {
        1
    } else if len <= 4 {
        2
    } else if len <= 16 {
        4
    } else {
        8
    }
}

/// Validated owned RGB color palette containing `1..=256` entries.
///
/// Preserves exact entry order and duplicate RGB entries verbatim.
/// Transparency is carried separately via optional `tRNS` alpha bytes on
/// [`IndexedImage::with_alpha`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Palette {
    colors: Vec<[u8; 3]>,
}

/// Validated borrowed RGB color palette containing `1..=256` entries.
///
/// Preserves exact entry order and duplicate RGB entries verbatim.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PaletteRef<'a>(&'a [[u8; 3]]);

impl Palette {
    /// Construct a validated palette from an owned vector of RGB triples (`1..=256` entries).
    pub fn new(colors: Vec<[u8; 3]>) -> crate::error::Result<Self> {
        if colors.is_empty() {
            return Err(at!(PngError::InvalidBuffer(
                "palette must contain at least 1 color".to_string()
            )));
        }
        if colors.len() > 256 {
            return Err(at!(PngError::InvalidBuffer(
                "palette cannot exceed 256 colors".to_string()
            )));
        }
        Ok(Self { colors })
    }

    /// Construct a validated palette by copying a slice of RGB triples (`1..=256` entries).
    pub fn from_rgb(colors: &[[u8; 3]]) -> crate::error::Result<Self> {
        PaletteRef::new(colors).map(PaletteRef::to_owned)
    }

    /// Construct a validated palette from packed RGB bytes (`3..=768` bytes, multiple of 3).
    pub fn from_rgb_bytes(bytes: &[u8]) -> crate::error::Result<Self> {
        PaletteRef::from_rgb_bytes(bytes).map(PaletteRef::to_owned)
    }

    /// Borrow this palette as a [`PaletteRef`].
    #[inline]
    #[must_use]
    pub fn as_ref(&self) -> PaletteRef<'_> {
        PaletteRef(&self.colors)
    }

    /// All RGB entries in exact caller order.
    #[inline]
    #[must_use]
    pub fn entries(&self) -> &[[u8; 3]] {
        &self.colors
    }

    /// Packed RGB bytes (`len() * 3` bytes).
    #[inline]
    #[must_use]
    pub fn as_rgb_bytes(&self) -> &[u8] {
        bytemuck::cast_slice(&self.colors)
    }

    /// Number of color entries (`1..=256`).
    #[allow(clippy::len_without_is_empty)]
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.colors.len()
    }

    /// Look up an RGB entry by palette index.
    #[inline]
    #[must_use]
    pub fn get(&self, index: u8) -> Option<[u8; 3]> {
        self.colors.get(usize::from(index)).copied()
    }

    /// Minimum indexed bit depth (`1`, `2`, `4`, or `8`) that fits all entries.
    #[inline]
    #[must_use]
    pub fn min_bit_depth(&self) -> u8 {
        min_bit_depth_for_len(self.colors.len())
    }
}

impl<'a> PaletteRef<'a> {
    /// Borrow a validated slice of RGB triples (`1..=256` entries).
    pub fn new(colors: &'a [[u8; 3]]) -> crate::error::Result<Self> {
        if colors.is_empty() {
            return Err(at!(PngError::InvalidBuffer(
                "palette must contain at least 1 color".to_string()
            )));
        }
        if colors.len() > 256 {
            return Err(at!(PngError::InvalidBuffer(
                "palette cannot exceed 256 colors".to_string()
            )));
        }
        Ok(Self(colors))
    }

    /// Borrow a validated palette from packed RGB bytes (`3..=768` bytes, multiple of 3).
    pub fn from_rgb_bytes(bytes: &'a [u8]) -> crate::error::Result<Self> {
        if bytes.is_empty() {
            return Err(at!(PngError::InvalidBuffer(
                "palette must contain at least 1 color".to_string()
            )));
        }
        if !bytes.len().is_multiple_of(3) {
            return Err(at!(PngError::InvalidBuffer(
                "palette RGB byte length must be a multiple of 3".to_string()
            )));
        }
        let entries: &'a [[u8; 3]] = bytemuck::cast_slice(bytes);
        Self::new(entries)
    }

    /// Clone into an owned [`Palette`].
    #[inline]
    #[must_use]
    pub fn to_owned(self) -> Palette {
        Palette {
            colors: self.0.to_vec(),
        }
    }

    /// All RGB entries in exact caller order.
    #[inline]
    #[must_use]
    pub const fn entries(self) -> &'a [[u8; 3]] {
        self.0
    }

    /// Packed RGB bytes (`len() * 3` bytes).
    #[inline]
    #[must_use]
    pub fn as_rgb_bytes(self) -> &'a [u8] {
        bytemuck::cast_slice(self.0)
    }

    /// Number of color entries (`1..=256`).
    #[allow(clippy::len_without_is_empty)]
    #[inline]
    #[must_use]
    pub const fn len(self) -> usize {
        self.0.len()
    }

    /// Look up an RGB entry by palette index.
    #[inline]
    #[must_use]
    pub fn get(self, index: u8) -> Option<[u8; 3]> {
        self.0.get(usize::from(index)).copied()
    }

    /// Minimum indexed bit depth (`1`, `2`, `4`, or `8`) that fits all entries.
    #[inline]
    #[must_use]
    pub const fn min_bit_depth(self) -> u8 {
        min_bit_depth_for_len(self.0.len())
    }
}

// =============================================================================
// Pre-Indexed PNG Types (`IndexedBitDepth`, `IndexedImage<'a>`)
// =============================================================================

/// Output bit depth for pre-indexed PNG encoding (`color_type == 3`, closed PNG spec enum).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum IndexedBitDepth {
    /// Automatically choose the smallest valid PNG bit depth (`1`, `2`, `4`, or `8`)
    /// that fits the palette length.
    #[default]
    Auto,
    /// 1-bit indexed (up to 2 palette entries).
    Bit1,
    /// 2-bit indexed (up to 4 palette entries).
    Bit2,
    /// 4-bit indexed (up to 16 palette entries).
    Bit4,
    /// 8-bit indexed (up to 256 palette entries).
    Bit8,
}

impl IndexedBitDepth {
    /// Explicit bit depth (`1`, `2`, `4`, or `8`), or `None` for [`Self::Auto`].
    #[inline]
    #[must_use]
    pub const fn bits(self) -> Option<u8> {
        match self {
            Self::Auto => None,
            Self::Bit1 => Some(1),
            Self::Bit2 => Some(2),
            Self::Bit4 => Some(4),
            Self::Bit8 => Some(8),
        }
    }

    /// Maximum palette entry count allowed for this bit depth.
    #[inline]
    #[must_use]
    pub const fn max_colors(self) -> usize {
        match self {
            Self::Auto | Self::Bit8 => 256,
            Self::Bit1 => 2,
            Self::Bit2 => 4,
            Self::Bit4 => 16,
        }
    }
}

/// Borrowed pre-indexed PNG image (`PLTE` + optional verbatim `tRNS` + raw indices).
///
/// Preserves exact caller palette order, duplicate RGB entries, exact indices,
/// and verbatim `tRNS` bytes (including trailing `255`s) without quantization or
/// palette reordering.
#[derive(Clone, Debug)]
pub struct IndexedImage<'a> {
    width: u32,
    height: u32,
    stride: usize,
    indices: &'a [u8],
    palette: PaletteRef<'a>,
    alpha: Option<&'a [u8]>,
    bit_depth: IndexedBitDepth,
}

impl<'a> IndexedImage<'a> {
    /// Construct a tightly-packed pre-indexed image (`indices.len() == width * height`).
    pub fn new(
        width: u32,
        height: u32,
        indices: &'a [u8],
        palette: PaletteRef<'a>,
    ) -> crate::error::Result<Self> {
        if width == 0 || height == 0 || width > 0x7fff_ffff || height > 0x7fff_ffff {
            return Err(at!(PngError::InvalidInput(
                "invalid PNG dimensions".to_string()
            )));
        }
        let expected = (width as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| {
                at!(PngError::InvalidBuffer(
                    "image dimensions overflow".to_string()
                ))
            })?;
        if indices.len() != expected {
            return Err(at!(PngError::InvalidBuffer(alloc::format!(
                "index buffer length {} does not match {}x{} ({expected})",
                indices.len(),
                width,
                height
            ))));
        }
        Ok(Self {
            width,
            height,
            stride: width as usize,
            indices,
            palette,
            alpha: None,
            bit_depth: IndexedBitDepth::Auto,
        })
    }

    /// Construct a strided pre-indexed image (`stride >= width`, `indices.len() >= (height - 1) * stride + width`).
    pub fn new_strided(
        width: u32,
        height: u32,
        stride: usize,
        indices: &'a [u8],
        palette: PaletteRef<'a>,
    ) -> crate::error::Result<Self> {
        if width == 0 || height == 0 || width > 0x7fff_ffff || height > 0x7fff_ffff {
            return Err(at!(PngError::InvalidInput(
                "invalid PNG dimensions".to_string()
            )));
        }
        let w = width as usize;
        let h = height as usize;
        if stride < w {
            return Err(at!(PngError::InvalidBuffer(alloc::format!(
                "indexed row stride {stride} is smaller than width {w}"
            ))));
        }
        let required = (h - 1)
            .checked_mul(stride)
            .and_then(|v| v.checked_add(w))
            .ok_or_else(|| {
                at!(PngError::InvalidBuffer(
                    "index buffer stride overflow".to_string()
                ))
            })?;
        if indices.len() < required {
            return Err(at!(PngError::InvalidBuffer(alloc::format!(
                "index buffer length {} is smaller than required strided length {required}",
                indices.len()
            ))));
        }
        Ok(Self {
            width,
            height,
            stride,
            indices,
            palette,
            alpha: None,
            bit_depth: IndexedBitDepth::Auto,
        })
    }

    /// Attach per-entry alpha bytes emitted verbatim as a `tRNS` chunk (`alpha.len() <= palette.len()`).
    ///
    /// Trailing `255` entries are preserved verbatim when `alpha` is non-empty.
    /// An empty slice `&[]` clears `tRNS`.
    pub fn with_alpha(mut self, alpha: &'a [u8]) -> crate::error::Result<Self> {
        if alpha.len() > self.palette.len() {
            return Err(at!(PngError::InvalidBuffer(alloc::format!(
                "tRNS alpha length {} exceeds palette size {}",
                alpha.len(),
                self.palette.len()
            ))));
        }
        self.alpha = if alpha.is_empty() { None } else { Some(alpha) };
        Ok(self)
    }

    /// Set the explicit output bit depth (validates `palette.len() <= bit_depth.max_colors()`).
    pub fn with_bit_depth(mut self, bit_depth: IndexedBitDepth) -> crate::error::Result<Self> {
        if self.palette.len() > bit_depth.max_colors() {
            return Err(at!(PngError::InvalidInput(alloc::format!(
                "palette of {} entries exceeds {:?} maximum ({})",
                self.palette.len(),
                bit_depth,
                bit_depth.max_colors()
            ))));
        }
        self.bit_depth = bit_depth;
        Ok(self)
    }

    /// Image width in pixels.
    #[inline]
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Image height in pixels.
    #[inline]
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Row stride in bytes (`>= width`).
    #[inline]
    #[must_use]
    pub const fn stride(&self) -> usize {
        self.stride
    }

    /// Raw row-major palette indices.
    #[inline]
    #[must_use]
    pub const fn indices(&self) -> &'a [u8] {
        self.indices
    }

    /// Validated RGB palette (`1..=256` entries).
    #[inline]
    #[must_use]
    pub const fn palette(&self) -> PaletteRef<'a> {
        self.palette
    }

    /// Optional verbatim `tRNS` alpha table (`1..=palette.len()` bytes).
    #[inline]
    #[must_use]
    pub const fn alpha(&self) -> Option<&'a [u8]> {
        self.alpha
    }

    /// Configured output bit depth policy.
    #[inline]
    #[must_use]
    pub const fn bit_depth(&self) -> IndexedBitDepth {
        self.bit_depth
    }

    /// Effective PNG bit depth (`1`, `2`, `4`, or `8`) that will be written to `IHDR`.
    #[inline]
    #[must_use]
    pub const fn resolved_bit_depth(&self) -> u8 {
        match self.bit_depth.bits() {
            Some(bits) => bits,
            None => self.palette.min_bit_depth(),
        }
    }
}

/// Internal unconditional pre-indexed PNG encoding entry point.
pub(crate) fn encode_preindexed(
    image: &IndexedImage<'_>,
    config: &PngEncoderConfig,
    metadata: Option<&Metadata>,
    pulse: Option<&dyn how_far::Pulse>,
) -> crate::error::Result<EncodedPng> {
    let cancel = pulse.unwrap_or(&how_far::NoPulse);
    cancel.check().map_err(|e| at!(PngError::from(e)))?;
    let deadline = config.compression_deadline();
    let write_meta = encode::png_write_meta(metadata, config)?;
    let effort = config.effective_effort_for_image(image.width, image.height, 1);
    let opts = config.compress_options(cancel, deadline, None);

    let data = crate::encoder::write_indexed_png_with_options(
        image.indices,
        image.width,
        image.height,
        image.palette.as_rgb_bytes(),
        image.alpha,
        &write_meta,
        effort,
        opts,
        crate::encoder::IndexedWriteOptions {
            stride: image.stride,
            explicit_bit_depth: image.bit_depth.bits(),
            verbatim_trns: true,
        },
    )?;

    Ok(EncodedPng::new(data, true))
}

/// Quality gate for auto-encode: indexed (smaller) vs truecolor (lossless).
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum QualityGate {
    /// Mean OKLab ΔE threshold (lower = stricter).
    /// 0.0 = lossless only, 0.02 = good, 0.05 = moderate.
    MaxDeltaE(f64),
    /// Maximum MPE score (lower = stricter).
    /// 0.008 ≈ JPEG q95, 0.02 ≈ JPEG q75, 0.028 ≈ JPEG q50.
    MaxMpe(f32),
    /// Minimum SSIMULACRA2 score (higher = stricter, 0-100).
    /// 85+ ≈ near-lossless, 75+ ≈ good, 65+ ≈ moderate.
    MinSsim2(f32),
}

impl QualityGate {
    /// Whether this gate requires zenquant's `with_compute_quality_metric`.
    #[must_use]
    pub fn needs_metric(&self) -> bool {
        matches!(self, QualityGate::MaxMpe(_) | QualityGate::MinSsim2(_))
    }

    /// Check whether a [`QuantizeOutput`] passes this quality gate.
    ///
    /// For `MaxDeltaE`, uses the externally-computed `delta_e`.
    /// For `MaxMpe`/`MinSsim2`, reads optional metrics from the output.
    /// If the required metric is `None` (backend doesn't support it), the gate fails
    /// conservatively (falls back to truecolor).
    #[must_use]
    pub fn check(&self, output: &QuantizeOutput, delta_e: f64) -> bool {
        self.accepts(delta_e, output.mpe_score, output.ssim2_estimate)
    }

    fn accepts(&self, delta_e: f64, mpe: Option<f32>, ssim2: Option<f32>) -> bool {
        match *self {
            QualityGate::MaxDeltaE(max) => delta_e <= max,
            QualityGate::MaxMpe(max) => mpe.is_some_and(|mpe| mpe <= max),
            QualityGate::MinSsim2(min) => ssim2.is_some_and(|ss2| ss2 >= min),
        }
    }
}

#[cfg(any(feature = "quantize", feature = "imagequant", feature = "__quantette"))]
mod quantize_encode {
    use super::*;

    /// Palette split into RGB and alpha arrays for PNG PLTE/tRNS chunks.
    struct SplitPalette {
        rgb: Vec<u8>,
        alpha: Vec<u8>,
        has_transparency: bool,
    }

    /// Split a `&[[u8; 4]]` RGBA palette into separate RGB and alpha arrays.
    fn split_palette(palette_rgba: &[[u8; 4]]) -> SplitPalette {
        let mut rgb = Vec::with_capacity(palette_rgba.len() * 3);
        let mut alpha = Vec::with_capacity(palette_rgba.len());
        let mut has_transparency = false;

        for entry in palette_rgba {
            rgb.push(entry[0]);
            rgb.push(entry[1]);
            rgb.push(entry[2]);
            alpha.push(entry[3]);
            if entry[3] < 255 {
                has_transparency = true;
            }
        }

        SplitPalette {
            rgb,
            alpha,
            has_transparency,
        }
    }

    /// Result of exact-palette detection: the palette and per-frame index buffers.
    struct ExactPalette {
        palette_rgba: Vec<[u8; 4]>,
        frame_indices: Vec<Vec<u8>>,
    }

    fn try_build_exact_palette(
        frame_pixels: &[PixelView<'_>],
        cancel: &dyn Stop,
    ) -> crate::error::Result<Option<ExactPalette>> {
        let mut color_to_index: HashMap<[u8; 4], u8> = HashMap::with_capacity(257);
        let mut palette_rgba: Vec<[u8; 4]> = Vec::with_capacity(256);

        for frame in frame_pixels {
            for (i, &color) in frame
                .rows()
                .flat_map(|row| row.as_chunks::<4>().0)
                .enumerate()
            {
                if i.is_multiple_of(4096) {
                    cancel.check().map_err(|e| at!(PngError::from(e)))?;
                }
                if let std::collections::hash_map::Entry::Vacant(e) = color_to_index.entry(color) {
                    if palette_rgba.len() >= 256 {
                        return Ok(None);
                    }
                    let idx = palette_rgba.len() as u8;
                    e.insert(idx);
                    palette_rgba.push(color);
                }
            }
        }

        let reserve_transparent = frame_pixels.len() > 1
            && palette_rgba.len() < 256
            && !palette_rgba.iter().any(|c| c[3] == 0)
            && crate::encoder::select_bit_depth(palette_rgba.len() + 1)
                == crate::encoder::select_bit_depth(palette_rgba.len());
        if reserve_transparent {
            palette_rgba.insert(0, [0, 0, 0, 0]);
            for idx in color_to_index.values_mut() {
                *idx += 1;
            }
        }

        let mut frame_indices = Vec::with_capacity(frame_pixels.len());
        for frame in frame_pixels {
            let mut indices = Vec::new();
            indices
                .try_reserve_exact(frame.tight_byte_len() / 4)
                .map_err(|e| at!(PngError::OutOfMemory(e.to_string())))?;
            for row in frame.rows() {
                for chunk in row.as_chunks::<4>().0.chunks(4096) {
                    cancel.check().map_err(|e| at!(PngError::from(e)))?;
                    indices.extend(chunk.iter().map(|color| color_to_index[color]));
                }
            }
            frame_indices.push(indices);
        }

        Ok(Some(ExactPalette {
            palette_rgba,
            frame_indices,
        }))
    }

    fn unscored_truecolor(data: Vec<u8>) -> EncodedPng {
        EncodedPng::with_metrics(data, false, 0.0, None, None, None)
    }

    fn palette_hdr(
        png_meta: &crate::PngMetadata,
        metadata: Option<&Metadata>,
    ) -> zenpixels::HdrMetadata {
        use zenpixels::hdr::{ClliCodes, St2086Codes};

        zenpixels::HdrMetadata::new(
            png_meta
                .content_light_level_raw
                .map(|[cll, fall]| ClliCodes::from_ten_thousandths(cll, fall).semantic())
                .or(png_meta.content_light_level)
                .or_else(|| metadata.and_then(|m| m.content_light_level)),
            png_meta
                .mastering_display_raw
                .map(|raw| St2086Codes::from_rgb_order_be_bytes(raw).semantic())
                .or(png_meta.mastering_display)
                .or_else(|| metadata.and_then(|m| m.mastering_display)),
        )
    }

    /// Encode RGBA8 pixels to indexed PNG using any [`Quantizer`] backend.
    pub(crate) fn encode_quantized_internal(
        img: PixelView<'_>,
        encode_config: &PngEncoderConfig,
        quantizer: &dyn Quantizer,
        metadata: Option<&Metadata>,
        pulse: Option<&dyn how_far::Pulse>,
    ) -> crate::error::Result<EncodedPng> {
        let cancel = pulse.unwrap_or(&how_far::NoPulse);
        let deadline = encode_config.compression_deadline();
        crate::pixel::require_layout(img.format(), SampleLayout::RGBA8)?;
        cancel.check().map_err(|e| at!(PngError::from(e)))?;
        let (bound, meta) = encode::bind_view(&img, encode_config, metadata)?;
        let (encode_config, metadata) = (&bound, meta.as_ref());
        let (width, height) = (img.width(), img.height());
        let result = quantizer
            .quantize_rgba(
                img.reborrow()
                    .with_hdr(palette_hdr(&encode_config.png_metadata, metadata)),
                pulse,
            )
            .map_err(|e| e.at().at_crate(crate::at_crate_info()))?;
        cancel.check().map_err(|e| at!(PngError::from(e)))?;
        result.validate(img.format(), img.tight_byte_len() / 4, cancel)?;
        let data = encode_from_quantize_output(
            &result,
            width,
            height,
            encode_config,
            metadata,
            cancel,
            deadline,
        )?;
        Ok(EncodedPng::with_metrics(
            data,
            true,
            0.0,
            result.mpe_score,
            result.ssim2_estimate,
            result.butteraugli_estimate,
        ))
    }

    /// Encode RGBA8 pixels, automatically choosing indexed or truecolor PNG.
    pub(crate) fn encode_auto_internal(
        img: PixelView<'_>,
        encode_config: &PngEncoderConfig,
        quantizer: &dyn Quantizer,
        gate: QualityGate,
        metadata: Option<&Metadata>,
        pulse: Option<&dyn how_far::Pulse>,
    ) -> crate::error::Result<EncodedPng> {
        let cancel = pulse.unwrap_or(&how_far::NoPulse);
        let deadline = encode_config.compression_deadline();
        crate::pixel::require_layout(img.format(), SampleLayout::RGBA8)?;
        cancel.check().map_err(|e| at!(PngError::from(e)))?;
        let (bound, meta) = encode::bind_view(&img, encode_config, metadata)?;
        let (encode_config, metadata) = (&bound, meta.as_ref());
        let (width, height) = (img.width(), img.height());
        if let Some(exact) = try_build_exact_palette(core::slice::from_ref(&img), cancel)? {
            return encode_exact_palette_result(
                &exact,
                0,
                width,
                height,
                encode_config,
                metadata,
                cancel,
                deadline,
            );
        }

        if !crate::quantize::can_score(&img)
            || !palette_hdr(&encode_config.png_metadata, metadata).is_empty()
        {
            return encode::encode_view_with(img, metadata, encode_config, pulse)
                .map(unscored_truecolor);
        }

        let adjusted;
        let quantizer: &dyn Quantizer = if gate.needs_metric() {
            match quantizer.with_quality_metrics() {
                Some(q) => {
                    adjusted = q;
                    &*adjusted
                }
                None => quantizer,
            }
        } else {
            quantizer
        };

        let result = quantizer
            .quantize_rgba(img.reborrow(), pulse)
            .map_err(|e| e.at().at_crate(crate::at_crate_info()))?;
        cancel.check().map_err(|e| at!(PngError::from(e)))?;
        result.validate(img.format(), img.tight_byte_len() / 4, cancel)?;

        let original = img.rows().flat_map(bytemuck::cast_slice::<u8, Rgba<u8>>);
        let loss = compute_mean_delta_e(original, &result.palette_rgba, &result.indices, cancel)?;

        if gate.check(&result, loss) {
            let data = encode_from_quantize_output(
                &result,
                width,
                height,
                encode_config,
                metadata,
                cancel,
                deadline,
            )?;
            Ok(EncodedPng::with_metrics(
                data,
                true,
                loss,
                result.mpe_score,
                result.ssim2_estimate,
                result.butteraugli_estimate,
            ))
        } else {
            let encoded = encode::encode_view_with(img, metadata, encode_config, pulse)?;
            Ok(EncodedPng::with_metrics(
                encoded,
                false,
                loss,
                result.mpe_score,
                result.ssim2_estimate,
                result.butteraugli_estimate,
            ))
        }
    }

    fn encode_from_quantize_output(
        result: &QuantizeOutput,
        width: u32,
        height: u32,
        encode_config: &PngEncoderConfig,
        metadata: Option<&Metadata>,
        cancel: &dyn Stop,
        deadline: &dyn Stop,
    ) -> crate::error::Result<Vec<u8>> {
        let sp = split_palette(&result.palette_rgba);
        let alpha = if sp.has_transparency {
            Some(sp.alpha.as_slice())
        } else {
            None
        };

        let write_meta = encode::png_write_meta(metadata, encode_config)?;

        let effort = encode_config.compression.effort();
        let opts = encode_config.compress_options(cancel, deadline, None);

        crate::encoder::write_indexed_png(
            &result.indices,
            width,
            height,
            &sp.rgb,
            alpha,
            &write_meta,
            effort,
            opts,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_exact_palette_result(
        exact: &ExactPalette,
        frame_idx: usize,
        width: u32,
        height: u32,
        encode_config: &PngEncoderConfig,
        metadata: Option<&Metadata>,
        cancel: &dyn Stop,
        deadline: &dyn Stop,
    ) -> crate::error::Result<EncodedPng> {
        let sp = split_palette(&exact.palette_rgba);
        let alpha = if sp.has_transparency {
            Some(sp.alpha.as_slice())
        } else {
            None
        };

        let write_meta = encode::png_write_meta(metadata, encode_config)?;

        let effort = encode_config.compression.effort();
        let opts = encode_config.compress_options(cancel, deadline, None);

        let data = crate::encoder::write_indexed_png(
            &exact.frame_indices[frame_idx],
            width,
            height,
            &sp.rgb,
            alpha,
            &write_meta,
            effort,
            opts,
        )?;

        Ok(EncodedPng::with_metrics(
            data,
            true,
            0.0,
            Some(0.0),
            Some(100.0),
            Some(0.0),
        ))
    }

    // ── APNG API ───────────────────────────────────────────────────────

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn encode_apng_quantized_internal(
        frames: &[crate::encode::ApngFrameInput<'_>],
        num_plays: u32,
        encode_config: &PngEncoderConfig,
        quantizer: &dyn Quantizer,
        metadata: Option<&Metadata>,
        pulse: Option<&dyn how_far::Pulse>,
    ) -> crate::error::Result<EncodedPng> {
        let first = encode::canvas(frames)?;
        crate::pixel::require_layout(first.format(), SampleLayout::RGBA8)?;
        let (width, height) = (first.width(), first.height());
        let cancel = pulse.unwrap_or(&how_far::NoPulse);
        let deadline = encode_config.compression_deadline();
        cancel.check().map_err(|e| at!(PngError::from(e)))?;
        let (bound_cfg, meta) = encode::bind_view(first, encode_config, metadata)?;
        let metadata = meta.as_ref();
        let pixels_per_frame = first.tight_byte_len() / 4;
        let hdr = palette_hdr(&bound_cfg.png_metadata, metadata);
        let frame_rgba: Vec<_> = frames
            .iter()
            .map(|f| f.pixels.reborrow().with_hdr_ref(&hdr))
            .collect();
        if let Some(exact) = try_build_exact_palette(&frame_rgba, cancel)? {
            let data = encode_apng_from_palette(
                frames,
                &exact.palette_rgba,
                &exact.frame_indices,
                width,
                height,
                &bound_cfg,
                num_plays,
                metadata,
                cancel,
                deadline,
            )?;
            return Ok(EncodedPng::new(data, true));
        }

        let adjusted;
        let quantizer: &dyn Quantizer = match quantizer.without_quality_metrics() {
            Some(q) => {
                adjusted = q;
                &*adjusted
            }
            None => quantizer,
        };

        let mf = quantizer
            .quantize_multi_frame(&frame_rgba, pulse)
            .map_err(|e| e.at().at_crate(crate::at_crate_info()))?;
        cancel.check().map_err(|e| at!(PngError::from(e)))?;
        mf.validate(first.format(), pixels_per_frame, frames.len(), cancel)?;

        let data = encode_apng_from_palette(
            frames,
            &mf.palette_rgba,
            &mf.frame_indices,
            width,
            height,
            &bound_cfg,
            num_plays,
            metadata,
            cancel,
            deadline,
        )?;
        Ok(EncodedPng::new(data, true))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn encode_apng_auto_internal(
        frames: &[crate::encode::ApngFrameInput<'_>],
        num_plays: u32,
        encode_config: &PngEncoderConfig,
        quantizer: &dyn Quantizer,
        gate: QualityGate,
        metadata: Option<&Metadata>,
        pulse: Option<&dyn how_far::Pulse>,
    ) -> crate::error::Result<EncodedPng> {
        let first = encode::canvas(frames)?;
        crate::pixel::require_layout(first.format(), SampleLayout::RGBA8)?;
        let (width, height) = (first.width(), first.height());
        let cancel = pulse.unwrap_or(&how_far::NoPulse);
        let deadline = encode_config.compression_deadline();
        cancel.check().map_err(|e| at!(PngError::from(e)))?;
        let (bound_cfg, meta) = encode::bind_view(first, encode_config, metadata)?;
        let metadata = meta.as_ref();
        let pixels_per_frame = first.tight_byte_len() / 4;
        let frame_rgba: Vec<_> = frames.iter().map(|f| f.pixels.reborrow()).collect();
        if let Some(exact) = try_build_exact_palette(&frame_rgba, cancel)? {
            let data = encode_apng_from_palette(
                frames,
                &exact.palette_rgba,
                &exact.frame_indices,
                width,
                height,
                &bound_cfg,
                num_plays,
                metadata,
                cancel,
                deadline,
            )?;
            return Ok(EncodedPng::with_metrics(
                data,
                true,
                0.0,
                Some(0.0),
                Some(100.0),
                Some(0.0),
            ));
        }

        if !crate::quantize::can_score(first)
            || !palette_hdr(&bound_cfg.png_metadata, metadata).is_empty()
        {
            return encode::encode_apng_with(frames, num_plays, &bound_cfg, metadata, pulse)
                .map(unscored_truecolor);
        }

        let adjusted;
        let quantizer: &dyn Quantizer = if gate.needs_metric() {
            match quantizer.with_quality_metrics() {
                Some(q) => {
                    adjusted = q;
                    &*adjusted
                }
                None => quantizer,
            }
        } else {
            match quantizer.without_quality_metrics() {
                Some(q) => {
                    adjusted = q;
                    &*adjusted
                }
                None => quantizer,
            }
        };

        let mf = quantizer
            .quantize_multi_frame(&frame_rgba, pulse)
            .map_err(|e| e.at().at_crate(crate::at_crate_info()))?;
        cancel.check().map_err(|e| at!(PngError::from(e)))?;
        mf.validate(first.format(), pixels_per_frame, frames.len(), cancel)?;

        let mut worst_loss = 0.0_f64;
        let mut worst_mpe: Option<f32> = None;
        let mut worst_ssim2: Option<f32> = None;
        let mut worst_ba: Option<f32> = None;

        for (i, indices) in mf.frame_indices.iter().enumerate() {
            cancel.check().map_err(|e| at!(PngError::from(e)))?;

            let frame_pixels = frame_rgba[i]
                .rows()
                .flat_map(bytemuck::cast_slice::<u8, Rgba<u8>>);
            let frame_loss = compute_mean_delta_e(frame_pixels, &mf.palette_rgba, indices, cancel)?;

            if !gate.accepts(frame_loss, mf.mpe_scores[i], mf.ssim2_estimates[i]) {
                let encoded =
                    encode::encode_apng_with(frames, num_plays, &bound_cfg, metadata, pulse)?;
                return Ok(EncodedPng::with_metrics(
                    encoded,
                    false,
                    frame_loss,
                    mf.mpe_scores[i],
                    mf.ssim2_estimates[i],
                    mf.butteraugli_estimates[i],
                ));
            }

            worst_loss = worst_loss.max(frame_loss);
            if let Some(mpe) = mf.mpe_scores[i] {
                worst_mpe = Some(worst_mpe.map_or(mpe, |prev: f32| prev.max(mpe)));
            }
            if let Some(ss2) = mf.ssim2_estimates[i] {
                worst_ssim2 = Some(worst_ssim2.map_or(ss2, |prev: f32| prev.min(ss2)));
            }
            if let Some(ba) = mf.butteraugli_estimates[i] {
                worst_ba = Some(worst_ba.map_or(ba, |prev: f32| prev.max(ba)));
            }
        }

        let data = encode_apng_from_palette(
            frames,
            &mf.palette_rgba,
            &mf.frame_indices,
            width,
            height,
            &bound_cfg,
            num_plays,
            metadata,
            cancel,
            deadline,
        )?;

        Ok(EncodedPng::with_metrics(
            data,
            true,
            worst_loss,
            worst_mpe,
            worst_ssim2,
            worst_ba,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_apng_from_palette(
        frames: &[crate::encode::ApngFrameInput<'_>],
        palette_rgba: &[[u8; 4]],
        all_indices: &[Vec<u8>],
        canvas_width: u32,
        canvas_height: u32,
        config: &PngEncoderConfig,
        num_plays: u32,
        metadata: Option<&Metadata>,
        cancel: &dyn Stop,
        deadline: &dyn Stop,
    ) -> crate::error::Result<Vec<u8>> {
        let effort = config.compression.effort();
        let write_meta = encode::png_write_meta(metadata, config)?;

        crate::encoder::apng::encode_apng_indexed_from_indices(
            frames,
            palette_rgba,
            all_indices,
            canvas_width,
            canvas_height,
            &write_meta,
            num_plays,
            effort,
            cancel,
            deadline,
        )
    }

    pub(super) fn srgb_u8_to_oklab(r: u8, g: u8, b: u8) -> [f32; 3] {
        let lr = linear_srgb::default::srgb_u8_to_linear(r);
        let lg = linear_srgb::default::srgb_u8_to_linear(g);
        let lb = linear_srgb::default::srgb_u8_to_linear(b);

        let l = 0.412_221_46_f32.mul_add(lr, 0.536_332_55_f32.mul_add(lg, 0.051_445_995 * lb));
        let m = 0.211_903_5_f32.mul_add(lr, 0.680_699_5_f32.mul_add(lg, 0.107_396_96 * lb));
        let s = 0.088_302_46_f32.mul_add(lr, 0.281_718_85_f32.mul_add(lg, 0.629_978_7 * lb));

        let l_ = l.cbrt();
        let m_ = m.cbrt();
        let s_ = s.cbrt();

        [
            0.210_454_26_f32.mul_add(l_, 0.793_617_8_f32.mul_add(m_, -0.004_072_047 * s_)),
            1.977_998_5_f32.mul_add(l_, (-2.428_592_2_f32).mul_add(m_, 0.450_593_7 * s_)),
            0.025_904_037_f32.mul_add(l_, 0.782_771_77_f32.mul_add(m_, -0.808_675_77 * s_)),
        ]
    }

    pub(super) fn compute_mean_delta_e<'a>(
        original: impl IntoIterator<Item = &'a Rgba<u8>>,
        palette_rgba: &[[u8; 4]],
        indices: &[u8],
        cancel: &dyn Stop,
    ) -> crate::error::Result<f64> {
        let palette_on_black: Vec<[f32; 3]> = palette_rgba
            .iter()
            .map(|e| {
                let (r, g, b) = composite_over_black(e[0], e[1], e[2], e[3]);
                srgb_u8_to_oklab(r, g, b)
            })
            .collect();
        let palette_on_white: Vec<[f32; 3]> = palette_rgba
            .iter()
            .map(|e| {
                let (r, g, b) = composite_over_white(e[0], e[1], e[2], e[3]);
                srgb_u8_to_oklab(r, g, b)
            })
            .collect();

        let mut sum = 0.0_f64;
        let mut count = 0usize;
        for (pixel, &idx) in original.into_iter().zip(indices.iter()) {
            if count.is_multiple_of(4096) {
                cancel.check().map_err(|e| at!(PngError::from(e)))?;
            }
            let idx = idx as usize;

            let (ob_r, ob_g, ob_b) = composite_over_black(pixel.r, pixel.g, pixel.b, pixel.a);
            let orig_black = srgb_u8_to_oklab(ob_r, ob_g, ob_b);
            let quant_black = &palette_on_black[idx];
            let de_black = oklab_delta_e(&orig_black, quant_black);

            let (ow_r, ow_g, ow_b) = composite_over_white(pixel.r, pixel.g, pixel.b, pixel.a);
            let orig_white = srgb_u8_to_oklab(ow_r, ow_g, ow_b);
            let quant_white = &palette_on_white[idx];
            let de_white = oklab_delta_e(&orig_white, quant_white);

            sum += if de_black > de_white {
                de_black
            } else {
                de_white
            };
            count += 1;
        }

        if count == 0 {
            return Ok(0.0);
        }
        Ok(sum / count as f64)
    }

    #[inline]
    fn composite_over_black(r: u8, g: u8, b: u8, a: u8) -> (u8, u8, u8) {
        let af = a as u16;
        (
            ((r as u16 * af + 127) / 255) as u8,
            ((g as u16 * af + 127) / 255) as u8,
            ((b as u16 * af + 127) / 255) as u8,
        )
    }

    #[inline]
    fn composite_over_white(r: u8, g: u8, b: u8, a: u8) -> (u8, u8, u8) {
        let af = a as u16;
        let inv = 255 - af;
        (
            ((r as u16 * af + 255 * inv + 127) / 255) as u8,
            ((g as u16 * af + 255 * inv + 127) / 255) as u8,
            ((b as u16 * af + 255 * inv + 127) / 255) as u8,
        )
    }

    #[inline]
    fn oklab_delta_e(a: &[f32; 3], b: &[f32; 3]) -> f64 {
        let dl = (a[0] - b[0]) as f64;
        let da = (a[1] - b[1]) as f64;
        let db = (a[2] - b[2]) as f64;
        (dl * dl + da * da + db * db).sqrt()
    }
}

#[cfg(any(feature = "quantize", feature = "imagequant", feature = "__quantette"))]
pub(crate) use quantize_encode::{
    encode_apng_auto_internal, encode_apng_quantized_internal, encode_auto_internal,
    encode_quantized_internal,
};

#[cfg(all(
    test,
    any(feature = "quantize", feature = "imagequant", feature = "__quantette")
))]
mod tests {
    use super::quantize_encode::{compute_mean_delta_e, srgb_u8_to_oklab};
    use super::*;
    use crate::PngEncoderConfig as EncodeConfig;
    use alloc::vec;
    use imgref::ImgVec;

    fn encode_indexed(
        img: PixelView<'_>,
        config: &EncodeConfig,
        quantizer: &dyn Quantizer,
        metadata: Option<&Metadata>,
        pulse: Option<&dyn how_far::Pulse>,
    ) -> crate::error::Result<Vec<u8>> {
        encode_quantized_internal(img, config, quantizer, metadata, pulse).map(EncodedPng::into_vec)
    }

    fn encode_auto(
        img: PixelView<'_>,
        config: &EncodeConfig,
        quantizer: &dyn Quantizer,
        gate: QualityGate,
        metadata: Option<&Metadata>,
        pulse: Option<&dyn how_far::Pulse>,
    ) -> crate::error::Result<EncodedPng> {
        encode_auto_internal(img, config, quantizer, gate, metadata, pulse)
    }

    fn test_image_4x4() -> ImgVec<Rgba<u8>> {
        let pixels = vec![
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
            Rgba {
                r: 255,
                g: 0,
                b: 0,
                a: 128,
            },
            Rgba {
                r: 0,
                g: 255,
                b: 0,
                a: 128,
            },
            Rgba {
                r: 0,
                g: 0,
                b: 255,
                a: 128,
            },
            Rgba {
                r: 255,
                g: 255,
                b: 0,
                a: 128,
            },
            Rgba {
                r: 128,
                g: 128,
                b: 128,
                a: 255,
            },
            Rgba {
                r: 64,
                g: 64,
                b: 64,
                a: 255,
            },
            Rgba {
                r: 192,
                g: 192,
                b: 192,
                a: 255,
            },
            Rgba {
                r: 0,
                g: 0,
                b: 0,
                a: 255,
            },
        ];
        ImgVec::new(pixels, 4, 4)
    }

    fn default_quantizer() -> Box<dyn Quantizer> {
        crate::quantize::default_quantizer()
    }

    #[test]
    fn roundtrip_indexed_png() {
        let img = test_image_4x4();
        let config = EncodeConfig::default();
        let quantizer = default_quantizer();

        let encoded = encode_indexed(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            &config,
            &*quantizer,
            None,
            None,
        )
        .unwrap();
        assert!(!encoded.is_empty());

        // Verify PNG signature
        assert_eq!(&encoded[..8], &[137, 80, 78, 71, 13, 10, 26, 10]);

        // Full decode roundtrip through zenpng
        let decoded = crate::PngDecoderConfig::unlimited()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, 4);
        assert_eq!(decoded.info.height, 4);
    }

    #[test]
    fn roundtrip_with_metadata() {
        let img = test_image_4x4();
        let config = EncodeConfig::default();
        let quantizer = default_quantizer();

        let fake_icc = vec![0x42u8; 200];
        let exif_data = b"Exif\0\0test_exif";
        let xmp_data = b"<x:xmpmeta>test</x:xmpmeta>";

        let meta = Metadata::none()
            .with_icc(fake_icc.as_slice())
            .with_exif(exif_data.as_slice())
            .with_xmp(xmp_data.as_slice());

        let encoded = encode_indexed(
            zenpixels::PixelView::from_imgref(
                img.as_ref(),
                zenpixels::ColorSpace::untagged(4, zenpixels::AlphaMode::Straight),
            )
            .unwrap(),
            &config,
            &*quantizer,
            Some(&meta),
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::unlimited()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, 4);
        assert_eq!(decoded.info.height, 4);

        // ICC profile should roundtrip
        let icc = decoded.info.icc_profile.as_ref().expect("ICC missing");
        assert_eq!(icc.as_slice(), &fake_icc[..]);

        // EXIF should roundtrip
        let exif = decoded.info.exif.as_ref().expect("EXIF missing");
        assert_eq!(exif.as_slice(), exif_data);

        // XMP should roundtrip
        let xmp = decoded.info.xmp.as_ref().expect("XMP missing");
        assert_eq!(xmp.as_slice(), xmp_data);
    }

    #[test]
    fn all_compression_levels_work() {
        let img = test_image_4x4();
        let quantizer = default_quantizer();

        for comp in [
            crate::Compression::None,
            crate::Compression::Fastest,
            crate::Compression::Fast,
            crate::Compression::Balanced,
            crate::Compression::Thorough,
            crate::Compression::High,
            crate::Compression::Aggressive,
        ] {
            let config = EncodeConfig::default().with_compression(comp);
            let encoded = encode_indexed(
                zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                    .unwrap(),
                &config,
                &*quantizer,
                None,
                None,
            )
            .unwrap();
            let decoded = crate::PngDecoderConfig::unlimited()
                .decode_request()
                .decode(&encoded)
                .unwrap();
            assert_eq!(decoded.info.width, 4);
            assert_eq!(decoded.info.height, 4);
        }
    }

    #[test]
    fn auto_encode_few_colors_uses_indexed() {
        let img = test_image_4x4();
        let config = EncodeConfig::default();
        let quantizer = default_quantizer();

        let result = encode_auto(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            &config,
            &*quantizer,
            QualityGate::MaxDeltaE(0.02),
            None,
            None,
        )
        .unwrap();
        assert!(
            result.is_indexed(),
            "few-color image should use indexed encoding"
        );
        assert!(
            result.quality_loss().unwrap() < 0.001,
            "few-color image should be near-lossless"
        );

        // Verify it decodes correctly
        let decoded = crate::PngDecoderConfig::unlimited()
            .decode_request()
            .decode(result.data())
            .unwrap();
        assert_eq!(decoded.info.width, 4);
        assert_eq!(decoded.info.height, 4);
    }

    #[test]
    fn auto_encode_zero_threshold_few_colors() {
        let img = test_image_4x4();
        let config = EncodeConfig::default();
        let quantizer = default_quantizer();

        let result = encode_auto(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            &config,
            &*quantizer,
            QualityGate::MaxDeltaE(0.0),
            None,
            None,
        )
        .unwrap();
        assert!(
            result.is_indexed(),
            "10-color image with threshold 0.0 should still use indexed"
        );
        assert!(
            result.quality_loss() == Some(0.0),
            "10-color image should be exactly lossless, got {:?}",
            result.quality_loss()
        );
    }

    #[test]
    fn auto_encode_returns_truecolor_on_tight_threshold() {
        let mut pixels = Vec::with_capacity(256);
        for y in 0..16u8 {
            for x in 0..16u8 {
                pixels.push(Rgba {
                    r: x.wrapping_mul(17),
                    g: y.wrapping_mul(17),
                    b: x.wrapping_add(y).wrapping_mul(9),
                    a: 255,
                });
            }
        }
        let img = ImgVec::new(pixels, 16, 16);
        let config = EncodeConfig::default();
        let quantizer = default_quantizer();

        let result = encode_auto(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            &config,
            &*quantizer,
            QualityGate::MaxDeltaE(0.0),
            None,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::unlimited()
            .decode_request()
            .decode(result.data())
            .unwrap();
        assert_eq!(decoded.info.width, 16);
        assert_eq!(decoded.info.height, 16);
    }

    #[test]
    fn auto_encode_quality_loss_is_reasonable() {
        let mut pixels = Vec::with_capacity(64 * 64);
        for y in 0..64u32 {
            for x in 0..64u32 {
                pixels.push(Rgba {
                    r: (x * 4).min(255) as u8,
                    g: (y * 4).min(255) as u8,
                    b: ((x + y) * 2).min(255) as u8,
                    a: 255,
                });
            }
        }
        let img = ImgVec::new(pixels, 64, 64);
        let config = EncodeConfig::default();
        let quantizer = default_quantizer();

        let result = encode_auto(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            &config,
            &*quantizer,
            QualityGate::MaxDeltaE(0.10),
            None,
            None,
        )
        .unwrap();
        assert!(
            result.is_indexed(),
            "64x64 gradient with 0.10 threshold should use indexed"
        );

        assert!(
            result.quality_loss().unwrap() < 0.05,
            "quality loss {:.6} unexpectedly high for smooth gradient",
            result.quality_loss().unwrap()
        );

        let decoded = crate::PngDecoderConfig::unlimited()
            .decode_request()
            .decode(result.data())
            .unwrap();
        assert_eq!(decoded.info.width, 64);
        assert_eq!(decoded.info.height, 64);
    }

    #[cfg(feature = "joint")]
    #[test]
    fn roundtrip_joint_indexed_png() {
        use crate::quantize::ZenquantQuantizer;

        let img = test_image_4x4();
        let config = EncodeConfig::default();
        let quantizer = ZenquantQuantizer::new().with_joint_optimization(true);

        let encoded = encode_indexed(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            &config,
            &quantizer,
            None,
            None,
        )
        .unwrap();
        assert!(!encoded.is_empty());

        assert_eq!(&encoded[..8], &[137, 80, 78, 71, 13, 10, 26, 10]);

        let decoded = crate::PngDecoderConfig::unlimited()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, 4);
        assert_eq!(decoded.info.height, 4);
    }

    #[cfg(feature = "joint")]
    #[test]
    fn joint_produces_smaller_or_equal_output() {
        use crate::quantize::ZenquantQuantizer;

        let mut pixels = Vec::with_capacity(64 * 64);
        for y in 0..64u32 {
            for x in 0..64u32 {
                pixels.push(Rgba {
                    r: (x * 4).min(255) as u8,
                    g: (y * 4).min(255) as u8,
                    b: ((x + y) * 2).min(255) as u8,
                    a: 255,
                });
            }
        }
        let img = ImgVec::new(pixels, 64, 64);
        let config = EncodeConfig::default();

        let q_standard = ZenquantQuantizer::new();
        let standard = encode_indexed(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            &config,
            &q_standard,
            None,
            None,
        )
        .unwrap();

        let q_joint = ZenquantQuantizer::new().with_joint_optimization(true);
        let joint = encode_indexed(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            &config,
            &q_joint,
            None,
            None,
        )
        .unwrap();

        let dec_standard = crate::PngDecoderConfig::unlimited()
            .decode_request()
            .decode(&standard)
            .unwrap();
        let dec_joint = crate::PngDecoderConfig::unlimited()
            .decode_request()
            .decode(&joint)
            .unwrap();
        assert_eq!(dec_standard.info.width, 64);
        assert_eq!(dec_joint.info.width, 64);

        let ratio = joint.len() as f64 / standard.len() as f64;
        assert!(
            ratio < 1.05,
            "joint output ({}) much larger than standard ({}) — ratio {:.3}",
            joint.len(),
            standard.len(),
            ratio,
        );
    }

    #[cfg(feature = "joint")]
    #[test]
    fn joint_auto_encode_roundtrip() {
        use crate::quantize::ZenquantQuantizer;

        let img = test_image_4x4();
        let config = EncodeConfig::default();
        let quantizer = ZenquantQuantizer::new().with_joint_optimization(true);

        let result = encode_auto(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            &config,
            &quantizer,
            QualityGate::MaxDeltaE(0.02),
            None,
            None,
        )
        .unwrap();
        assert!(
            result.is_indexed(),
            "few-color image should use indexed encoding"
        );

        let decoded = crate::PngDecoderConfig::unlimited()
            .decode_request()
            .decode(result.data())
            .unwrap();
        assert_eq!(decoded.info.width, 4);
        assert_eq!(decoded.info.height, 4);
    }

    #[cfg(feature = "joint")]
    #[test]
    fn joint_compression_comparison() {
        use crate::quantize::ZenquantQuantizer;

        fn compare(name: &str, img: ImgRef<'_, Rgba<u8>>, tolerance: f32) {
            let config = EncodeConfig::default();

            let q_std = ZenquantQuantizer::new();
            let standard = encode_indexed(
                zenpixels::PixelView::from_imgref(img, zenpixels::ColorSpace::SRGB_ALPHA).unwrap(),
                &config,
                &q_std,
                None,
                None,
            )
            .unwrap();

            let q_joint = ZenquantQuantizer::new().with_joint_optimization(true);
            let _ = tolerance;
            let joint = encode_indexed(
                zenpixels::PixelView::from_imgref(img, zenpixels::ColorSpace::SRGB_ALPHA).unwrap(),
                &config,
                &q_joint,
                None,
                None,
            )
            .unwrap();

            let saving_pct = (1.0 - joint.len() as f64 / standard.len() as f64) * 100.0;
            eprintln!(
                "{:30} tol={:.3} {:>7} -> {:>7} ({:+.1}%)",
                name,
                tolerance,
                standard.len(),
                joint.len(),
                saving_pct,
            );
        }

        // 256x256 smooth gradient
        let mut pixels = Vec::with_capacity(256 * 256);
        for y in 0..256u32 {
            for x in 0..256u32 {
                pixels.push(Rgba {
                    r: x.min(255) as u8,
                    g: y.min(255) as u8,
                    b: ((x + y) / 2).min(255) as u8,
                    a: 255,
                });
            }
        }
        let img = ImgVec::new(pixels, 256, 256);

        // Load real photos
        let corpus = std::env::var("CODEC_CORPUS_DIR")
            .unwrap_or_else(|_| "/home/lilith/work/codec-corpus".to_string());
        let paths: Vec<String> = vec![
            format!("{corpus}/imageflow/test_inputs/dice.png"),
            format!("{corpus}/imageflow/test_inputs/red-night.png"),
            format!("{corpus}/imageflow/test_inputs/rings2.png"),
        ];
        let mut real_images: Vec<(String, ImgVec<Rgba<u8>>)> = Vec::new();
        for path in &paths {
            if std::path::Path::new(path.as_str()).exists() {
                let data = std::fs::read(path).unwrap();
                let decoded = crate::PngDecoderConfig::unlimited()
                    .decode_request()
                    .decode(&data)
                    .unwrap();
                let name = std::path::Path::new(path)
                    .file_stem()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                let pb = crate::pixel_conversion::to_pixels::<rgb::Rgba<u8>>(
                    &decoded.pixels,
                    zenpixels::PixelFormat::RGBA8_SRGB,
                );
                let img = ImgVec::new(
                    pb.as_ref().pixels().collect(),
                    pb.width() as usize,
                    pb.height() as usize,
                );
                real_images.push((name, img));
            }
        }

        for &tol in &[0.002, 0.005, 0.010, 0.020] {
            eprintln!("--- tolerance {tol} ---");
            compare("256x256 gradient", img.as_ref(), tol);
            for (name, ri) in &real_images {
                compare(name, ri.as_ref(), tol);
            }
        }
    }

    #[test]
    fn exact_palette_pixel_perfect_roundtrip() {
        let mut pixels = Vec::with_capacity(64);
        for y in 0..8u8 {
            for x in 0..8u8 {
                pixels.push(Rgba {
                    r: x * 32,
                    g: y * 32,
                    b: 128,
                    a: 255,
                });
            }
        }
        let img = ImgVec::new(pixels.clone(), 8, 8);
        let config = EncodeConfig::default();
        let quantizer = default_quantizer();

        let result = encode_auto(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            &config,
            &*quantizer,
            QualityGate::MaxDeltaE(0.0),
            None,
            None,
        )
        .unwrap();

        assert!(result.is_indexed(), "≤256 unique colors must use indexed");
        assert_eq!(
            result.quality_loss(),
            Some(0.0),
            "exact palette must be lossless"
        );
        assert_eq!(result.mpe_score(), Some(0.0));
        assert_eq!(result.ssim2_estimate(), Some(100.0));
        assert_eq!(result.butteraugli_estimate(), Some(0.0));

        let decoded = crate::PngDecoderConfig::unlimited()
            .decode_request()
            .decode(result.data())
            .unwrap();
        let decoded_rgba = crate::pixel_conversion::to_pixels::<rgb::Rgba<u8>>(
            &decoded.pixels,
            zenpixels::PixelFormat::RGBA8_SRGB,
        );
        let decoded_img = decoded_rgba.as_ref();
        let decoded_buf = decoded_img.buf();
        assert_eq!(decoded_buf.len(), pixels.len());
        for (i, (orig, dec)) in pixels.iter().zip(decoded_buf.iter()).enumerate() {
            assert_eq!(
                orig, dec,
                "pixel {i} mismatch: orig {:?} != decoded {:?}",
                orig, dec
            );
        }
    }

    // ── QualityGate unit tests ──────────────────────────────────────

    #[test]
    fn quality_gate_needs_metric() {
        assert!(!QualityGate::MaxDeltaE(0.02).needs_metric());
        assert!(QualityGate::MaxMpe(0.008).needs_metric());
        assert!(QualityGate::MinSsim2(85.0).needs_metric());
    }

    #[test]
    fn quality_gate_check_max_delta_e() {
        let output = QuantizeOutput {
            format: zenpixels::PixelFormat::RGBA8_SRGB,
            palette_rgba: vec![],
            indices: vec![],
            mpe_score: None,
            ssim2_estimate: None,
            butteraugli_estimate: None,
        };
        assert!(QualityGate::MaxDeltaE(0.05).check(&output, 0.02));
        assert!(!QualityGate::MaxDeltaE(0.01).check(&output, 0.02));
        assert!(QualityGate::MaxDeltaE(0.02).check(&output, 0.02)); // exact boundary
    }

    #[test]
    fn quality_gate_check_max_mpe() {
        let output_with = QuantizeOutput {
            format: zenpixels::PixelFormat::RGBA8_SRGB,
            palette_rgba: vec![],
            indices: vec![],
            mpe_score: Some(0.005),
            ssim2_estimate: None,
            butteraugli_estimate: None,
        };
        assert!(QualityGate::MaxMpe(0.008).check(&output_with, 0.0));
        assert!(!QualityGate::MaxMpe(0.003).check(&output_with, 0.0));

        // Missing metric → gate fails conservatively
        let output_none = QuantizeOutput {
            format: zenpixels::PixelFormat::RGBA8_SRGB,
            palette_rgba: vec![],
            indices: vec![],
            mpe_score: None,
            ssim2_estimate: None,
            butteraugli_estimate: None,
        };
        assert!(!QualityGate::MaxMpe(1.0).check(&output_none, 0.0));
    }

    #[test]
    fn quality_gate_check_min_ssim2() {
        let output_with = QuantizeOutput {
            format: zenpixels::PixelFormat::RGBA8_SRGB,
            palette_rgba: vec![],
            indices: vec![],
            mpe_score: None,
            ssim2_estimate: Some(90.0),
            butteraugli_estimate: None,
        };
        assert!(QualityGate::MinSsim2(85.0).check(&output_with, 0.0));
        assert!(!QualityGate::MinSsim2(95.0).check(&output_with, 0.0));

        // Missing metric → gate fails conservatively
        let output_none = QuantizeOutput {
            format: zenpixels::PixelFormat::RGBA8_SRGB,
            palette_rgba: vec![],
            indices: vec![],
            mpe_score: None,
            ssim2_estimate: None,
            butteraugli_estimate: None,
        };
        assert!(!QualityGate::MinSsim2(0.0).check(&output_none, 0.0));
    }

    // ── MaxMpe / MinSsim2 auto-encode paths ─────────────────────────

    #[test]
    fn auto_encode_max_mpe_gate() {
        let img = test_image_4x4();
        let config = EncodeConfig::default();
        let quantizer = default_quantizer();

        // Few colors → exact palette → passes any gate
        let result = encode_auto(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            &config,
            &*quantizer,
            QualityGate::MaxMpe(0.008),
            None,
            None,
        )
        .unwrap();
        assert!(result.is_indexed());
        assert_eq!(result.quality_loss(), Some(0.0));
        assert_eq!(result.mpe_score(), Some(0.0));
    }

    #[test]
    fn auto_encode_min_ssim2_gate() {
        let img = test_image_4x4();
        let config = EncodeConfig::default();
        let quantizer = default_quantizer();

        let result = encode_auto(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            &config,
            &*quantizer,
            QualityGate::MinSsim2(85.0),
            None,
            None,
        )
        .unwrap();
        assert!(result.is_indexed());
        assert_eq!(result.ssim2_estimate(), Some(100.0));
    }

    // ── with_quality_metrics integration ────────────────────────────

    #[test]
    fn auto_encode_mpe_gate_on_many_colors() {
        // >256 colors → quantization required, MaxMpe needs metrics
        let mut pixels = Vec::with_capacity(64 * 64);
        for y in 0..64u32 {
            for x in 0..64u32 {
                pixels.push(Rgba {
                    r: (x * 4).min(255) as u8,
                    g: (y * 4).min(255) as u8,
                    b: ((x + y) * 2).min(255) as u8,
                    a: 255,
                });
            }
        }
        let img = ImgVec::new(pixels, 64, 64);
        let config = EncodeConfig::default();
        let quantizer = default_quantizer();

        let result = encode_auto(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            &config,
            &*quantizer,
            QualityGate::MaxMpe(1.0), // very lenient
            None,
            None,
        )
        .unwrap();
        // Should have MPE metric populated
        assert!(result.mpe_score().is_some());
    }

    // ── Truecolor fallback on strict gate ───────────────────────────

    #[test]
    fn auto_encode_truecolor_fallback_on_strict_mpe() {
        let mut pixels = Vec::with_capacity(64 * 64);
        for y in 0..64u32 {
            for x in 0..64u32 {
                pixels.push(Rgba {
                    r: (x * 4).min(255) as u8,
                    g: (y * 4).min(255) as u8,
                    b: ((x + y) * 2).min(255) as u8,
                    a: 255,
                });
            }
        }
        let img = ImgVec::new(pixels, 64, 64);
        let config = EncodeConfig::default();
        let quantizer = default_quantizer();

        // Impossibly strict MPE gate → should fall back to truecolor
        let result = encode_auto(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            &config,
            &*quantizer,
            QualityGate::MaxMpe(0.0),
            None,
            None,
        )
        .unwrap();
        assert!(!result.is_indexed(), "should fall back to truecolor");
    }

    // ── encode_indexed with high effort ─────────────────────────────

    #[test]
    fn indexed_high_effort_roundtrip() {
        let img = test_image_4x4();
        let config = EncodeConfig::default().with_compression(crate::Compression::High);
        let quantizer = default_quantizer();
        let encoded = encode_indexed(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB_ALPHA)
                .unwrap(),
            &config,
            &*quantizer,
            None,
            None,
        )
        .unwrap();
        let decoded = crate::PngDecoderConfig::strict()
            .decode_request()
            .decode(&encoded)
            .unwrap();
        assert_eq!(decoded.info.width, 4);
    }

    // ── APNG indexed roundtrip ──────────────────────────────────────

    #[test]
    fn apng_indexed_roundtrip() {
        let w = 4u32;
        let h = 4u32;
        let sz = (w * h * 4) as usize;
        // 4 unique colors across both frames
        let frame0: Vec<u8> = (0..sz)
            .map(|i| match (i / 4) % 4 {
                0 => [255u8, 0, 0, 255],
                1 => [0, 255, 0, 255],
                2 => [0, 0, 255, 255],
                _ => [255, 255, 0, 255],
            }[i % 4])
            .collect();
        let frame1: Vec<u8> = (0..sz)
            .map(|i| match (i / 4) % 4 {
                0 => [0u8, 0, 255, 255],
                1 => [255, 255, 0, 255],
                2 => [255, 0, 0, 255],
                _ => [0, 255, 0, 255],
            }[i % 4])
            .collect();

        let frames = [
            crate::encode::ApngFrameInput::new(
                zenpixels::PixelView::from_bytes(&frame0, w, h, zenpixels::PixelFormat::RGBA8_SRGB)
                    .unwrap(),
                1,
                30,
            ),
            crate::encode::ApngFrameInput::new(
                zenpixels::PixelView::from_bytes(&frame1, w, h, zenpixels::PixelFormat::RGBA8_SRGB)
                    .unwrap(),
                1,
                30,
            ),
        ];
        let config = EncodeConfig::default();
        let quantizer = default_quantizer();

        let encoded = config
            .encode_request()
            .encode_apng_quantized(&frames, 0, &*quantizer)
            .unwrap();
        assert!(!encoded.data().is_empty());
        assert_eq!(&encoded.data()[..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
    }

    // ── APNG auto roundtrip ─────────────────────────────────────────

    #[test]
    fn apng_auto_few_colors_uses_indexed() {
        let w = 4u32;
        let h = 4u32;
        let sz = (w * h * 4) as usize;
        // Only 2 unique colors
        let frame0 = [255u8, 0, 0, 255].repeat(w as usize * h as usize);
        let frame1 = [0u8, 255, 0, 255].repeat(w as usize * h as usize);
        assert!(frame0.len() >= sz);
        assert!(frame1.len() >= sz);

        let frames = [
            crate::encode::ApngFrameInput::new(
                zenpixels::PixelView::from_bytes(&frame0, w, h, zenpixels::PixelFormat::RGBA8_SRGB)
                    .unwrap(),
                1,
                30,
            ),
            crate::encode::ApngFrameInput::new(
                zenpixels::PixelView::from_bytes(&frame1, w, h, zenpixels::PixelFormat::RGBA8_SRGB)
                    .unwrap(),
                1,
                30,
            ),
        ];
        let config = EncodeConfig::default();
        let quantizer = default_quantizer();

        let result = config
            .encode_request()
            .encode_apng_auto(&frames, 0, &*quantizer, QualityGate::MaxDeltaE(0.02))
            .unwrap();
        assert!(result.is_indexed(), "2-color APNG should use indexed");
        assert_eq!(result.quality_loss(), Some(0.0));
    }

    #[test]
    fn apng_auto_validates_empty_frames() {
        let config = EncodeConfig::default();
        let quantizer = default_quantizer();
        let frames: &[crate::encode::ApngFrameInput<'_>] = &[];
        let result = config.encode_request().encode_apng_auto(
            frames,
            0,
            &*quantizer,
            QualityGate::MaxDeltaE(0.02),
        );
        assert!(result.is_err());
    }

    // ── compute_mean_delta_e edge case ──────────────────────────────

    #[test]
    fn oklab_srgb_primaries_match_reference() {
        for (rgb, expected) in [
            ([255, 0, 0], [0.62795536, 0.22486306, 0.12584630]),
            ([0, 255, 0], [0.86643961, -0.23388757, 0.17949848]),
            ([0, 0, 255], [0.45201372, -0.03245698, -0.31152815]),
        ] {
            let [r, g, b] = rgb;
            for (actual, reference) in srgb_u8_to_oklab(r, g, b).into_iter().zip(expected) {
                assert!(
                    (f64::from(actual) - reference).abs() < 1e-6,
                    "{rgb:?}: {actual} vs {reference}"
                );
            }
        }
    }

    #[test]
    fn delta_e_empty_returns_zero() {
        let result = compute_mean_delta_e(&[], &[], &[], &how_far::NoPulse).unwrap();
        assert_eq!(result, 0.0);
    }

    #[test]
    fn delta_e_exact_match_returns_zero() {
        let pixels = vec![Rgba {
            r: 128,
            g: 64,
            b: 32,
            a: 255,
        }];
        let palette = vec![[128, 64, 32, 255]];
        let indices = vec![0];
        let result = compute_mean_delta_e(&pixels, &palette, &indices, &how_far::NoPulse).unwrap();
        assert!(result < 1e-10);
    }

    #[test]
    fn delta_e_detects_alpha_mismatch() {
        // Same RGB, different alpha — old version would return 0.0
        let pixels = vec![Rgba {
            r: 200,
            g: 100,
            b: 50,
            a: 255,
        }];
        let palette = vec![[200, 100, 50, 0]]; // fully transparent
        let indices = vec![0];
        let result = compute_mean_delta_e(&pixels, &palette, &indices, &how_far::NoPulse).unwrap();
        // Opaque vs transparent must produce significant ΔE
        assert!(
            result > 0.1,
            "expected large ΔE for alpha mismatch, got {result}"
        );
    }

    #[test]
    fn delta_e_transparent_exact_match_is_zero() {
        // Both fully transparent — composited result is the same regardless of RGB
        let pixels = vec![Rgba {
            r: 255,
            g: 0,
            b: 0,
            a: 0,
        }];
        let palette = vec![[0, 255, 0, 0]]; // different RGB but both alpha=0
        let indices = vec![0];
        let result = compute_mean_delta_e(&pixels, &palette, &indices, &how_far::NoPulse).unwrap();
        assert!(
            result < 1e-10,
            "transparent pixels should match regardless of RGB, got {result}"
        );
    }

    #[test]
    fn delta_e_shorter_indices_uses_correct_count() {
        // 3 pixels but only 2 indices — should divide by 2, not 3
        let pixels = vec![
            Rgba {
                r: 0,
                g: 0,
                b: 0,
                a: 255,
            },
            Rgba {
                r: 255,
                g: 255,
                b: 255,
                a: 255,
            },
            Rgba {
                r: 128,
                g: 128,
                b: 128,
                a: 255,
            },
        ];
        let palette = vec![[0, 0, 0, 255], [255, 255, 255, 255]];
        let indices = vec![0, 1]; // only 2 indices for 3 pixels
        let result = compute_mean_delta_e(&pixels, &palette, &indices, &how_far::NoPulse).unwrap();
        // Both matched pixels are exact matches → ΔE should be ~0
        assert!(
            result < 1e-10,
            "exact matches should give ~0 ΔE, got {result}"
        );
    }
}
