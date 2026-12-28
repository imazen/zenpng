//! PNG source analysis and re-encoding recommendations.
//!
//! PNG is lossless, so there is no "quality level" to detect. Instead, this
//! module analyzes the PNG structure to determine:
//!
//! - **Color type and bit depth** — can we reduce it?
//! - **Interlacing** — Adam7 hurts compression ratio
//! - **Palette usage** — is indexed encoding possible/beneficial?
//! - **Compression efficiency** — is re-encoding likely to reduce size?
//! - **Encoder hints** — text chunks may identify the tool that created it
//!
//! # Example
//!
//! ```rust,ignore
//! use zenpng::detect::{probe, CompressionAssessment};
//!
//! let png_data = std::fs::read("image.png").unwrap();
//! let info = probe(&png_data).unwrap();
//!
//! println!("Color type: {:?}, bit depth: {}", info.color_type, info.bit_depth);
//!
//! if let Some(tool) = &info.creating_tool {
//!     println!("Created by: {}", tool);
//! }
//!
//! match info.compression_assessment {
//!     CompressionAssessment::Optimal => println!("Already well-compressed"),
//!     CompressionAssessment::Improvable { estimated_saving_pct } => {
//!         println!("Could save ~{:.0}% with better compression", estimated_saving_pct);
//!     }
//! }
//! ```

use alloc::string::String;
use alloc::vec::Vec;

/// Result of probing a PNG file.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct PngProbe {
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
    /// PNG color type.
    pub color_type: ColorType,
    /// Bits per channel (1, 2, 4, 8, or 16).
    pub bit_depth: u8,
    /// Whether the image has alpha (color type 4/6 or tRNS chunk).
    pub has_alpha: bool,
    /// Whether the image uses Adam7 interlacing.
    pub interlaced: bool,
    /// What kind of image sequence the file contains.
    pub sequence: zencodec::ImageSequence,
    /// Number of palette entries (0 if not indexed).
    pub palette_size: u16,
    /// Software/tool that created this PNG, if detectable.
    pub creating_tool: Option<String>,
    /// Original gAMA value, in PNG's units of 1/100,000.
    pub source_gamma: Option<u32>,
    /// Original sRGB rendering intent, if present.
    pub srgb_intent: Option<u8>,
    /// Original cHRM chromaticities. Higher-priority chunks may govern rendering.
    pub chromaticities: Option<crate::decode::PngChromaticities>,
    /// Total IDAT compressed data size in bytes.
    pub compressed_data_size: u64,
    /// Total raw (uncompressed) image data size in bytes.
    pub raw_data_size: u64,
    /// Compression ratio (compressed / raw). Lower = better compression.
    pub compression_ratio: f32,
    /// Assessment of whether re-encoding could improve compression.
    pub compression_assessment: CompressionAssessment,
    /// Recommendations for re-encoding.
    pub recommendations: Vec<Recommendation>,
}

/// PNG color type (closed PNG specification enum).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorType {
    /// Grayscale (type 0).
    Grayscale,
    /// RGB truecolor (type 2).
    Rgb,
    /// Indexed / palette (type 3).
    Indexed,
    /// Grayscale + alpha (type 4).
    GrayscaleAlpha,
    /// RGBA truecolor + alpha (type 6).
    Rgba,
}

impl ColorType {
    /// Parse a PNG IHDR color type byte (`0`, `2`, `3`, `4`, or `6`).
    #[must_use]
    pub const fn from_png_byte(ct: u8) -> Option<Self> {
        match ct {
            0 => Some(Self::Grayscale),
            2 => Some(Self::Rgb),
            3 => Some(Self::Indexed),
            4 => Some(Self::GrayscaleAlpha),
            6 => Some(Self::Rgba),
            _ => None,
        }
    }

    /// PNG IHDR color type byte (`0`, `2`, `3`, `4`, or `6`).
    #[must_use]
    pub const fn to_png_byte(self) -> u8 {
        match self {
            Self::Grayscale => 0,
            Self::Rgb => 2,
            Self::Indexed => 3,
            Self::GrayscaleAlpha => 4,
            Self::Rgba => 6,
        }
    }

    /// Channels for this color type.
    const fn channels(self) -> u8 {
        match self {
            Self::Grayscale => 1,
            Self::Rgb => 3,
            Self::Indexed => 1,
            Self::GrayscaleAlpha => 2,
            Self::Rgba => 4,
        }
    }
}

/// How well-compressed this PNG is relative to what zenpng can achieve.
#[derive(Debug, Clone)]
pub enum CompressionAssessment {
    /// Already well-compressed — re-encoding is unlikely to help much (<5%).
    Optimal,
    /// Re-encoding could reduce file size.
    Improvable {
        /// Estimated percentage reduction achievable (0-100).
        estimated_saving_pct: f32,
    },
}

/// Re-encoding recommendation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recommendation {
    /// Image uses Adam7 interlacing which hurts compression.
    /// Non-interlaced re-encoding will be smaller.
    RemoveInterlacing,
    /// RGBA image with no transparent pixels — could be RGB.
    DropUnusedAlpha,
    /// 16-bit image that could be 8-bit without precision loss.
    ReduceBitDepth,
    /// Truecolor image with few unique colors — indexed would be smaller.
    ConvertToIndexed {
        /// Estimated unique color count (0 = unknown).
        estimated_colors: u32,
    },
    /// Already optimally compressed — no action needed.
    AlreadyOptimal,
}

/// Errors that can occur during PNG probing.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProbeError {
    /// Data is too short to be a PNG file.
    TooShort,
    /// Missing PNG signature.
    NotPng,
    /// PNG structure is truncated before completing the header or chunks.
    Truncated,
    /// PNG structure is malformed (invalid IHDR, bad chunk length, etc.).
    Malformed,
    /// Probing was cancelled via cooperative [`how_far::Pulse`].
    Cancelled(enough::StopReason),
}

impl core::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::TooShort => write!(f, "data too short to be a PNG file"),
            Self::NotPng => write!(f, "not a PNG file (missing signature)"),
            Self::Truncated => write!(f, "truncated PNG file"),
            Self::Malformed => write!(f, "malformed PNG file"),
            Self::Cancelled(reason) => write!(f, "probe cancelled: {reason}"),
        }
    }
}

impl std::error::Error for ProbeError {}

/// PNG signature bytes.
const PNG_SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];

/// Probe a PNG file from its raw bytes.
///
/// Parses the chunk structure to extract image properties, identify the
/// creating tool, measure compression ratio, and recommend re-encoding
/// strategies. No pixel decoding is performed.
pub fn probe(data: &[u8]) -> Result<PngProbe, whereat::At<ProbeError>> {
    probe_with(data, None)
}

/// Probe a PNG file from its raw bytes with an optional cooperative [`how_far::Pulse`].
pub fn probe_with(
    data: &[u8],
    pulse: Option<&dyn how_far::Pulse>,
) -> Result<PngProbe, whereat::At<ProbeError>> {
    if let Some(p) = pulse {
        p.check()
            .map_err(|reason| whereat::at!(ProbeError::Cancelled(reason)))?;
    }
    if data.len() < 8 {
        return Err(whereat::at!(ProbeError::TooShort));
    }
    if data[..8] != PNG_SIG {
        return Err(whereat::at!(ProbeError::NotPng));
    }

    // Parse IHDR
    if data.len() < 8 + 8 + 13 {
        return Err(whereat::at!(ProbeError::Truncated));
    }
    let ihdr_len = u32::from_be_bytes(data[8..12].try_into().unwrap()) as usize;
    if &data[12..16] != b"IHDR" || ihdr_len != 13 {
        return Err(whereat::at!(ProbeError::Malformed));
    }
    if data.len() < 33 {
        return Err(whereat::at!(ProbeError::Truncated));
    }
    crate::decoder::probe_png_with(data, true)
        .map(|info| PngProbe::from_info(&info))
        .map_err(|e| {
            e.map_error(|err| match err {
                crate::PngError::Truncated(_) => ProbeError::Truncated,
                crate::PngError::NotPng(_) => ProbeError::NotPng,
                crate::PngError::Stopped(reason) => ProbeError::Cancelled(reason),
                _ => ProbeError::Malformed,
            })
            .at()
            .at_crate(crate::at_crate_info())
        })
}

/// Fields pulled together from a chunk scan or from decoder state, used to
/// build a [`PngProbe`] via the shared heuristics.
struct ProbeInputs {
    width: u32,
    height: u32,
    color_type: ColorType,
    bit_depth: u8,
    has_alpha: bool,
    has_trns: bool,
    interlaced: bool,
    sequence: zencodec::ImageSequence,
    palette_size: u16,
    creating_tool: Option<String>,
    source_gamma: Option<u32>,
    srgb_intent: Option<u8>,
    chromaticities: Option<crate::decode::PngChromaticities>,
    idat_total: u64,
}

fn assemble_probe(inp: ProbeInputs) -> PngProbe {
    // Calculate raw data size
    let channels = if inp.has_trns && inp.color_type == ColorType::Indexed {
        1 // indexed stays 1 channel even with tRNS
    } else {
        inp.color_type.channels()
    };
    let raw_data_size =
        inp.width as u64 * inp.height as u64 * channels as u64 * (inp.bit_depth.max(8) as u64 / 8);

    let compression_ratio = if raw_data_size > 0 {
        inp.idat_total as f32 / raw_data_size as f32
    } else {
        1.0
    };

    // Assess compression quality
    // Well-optimized PNGs typically achieve 0.3-0.7 ratio for photos,
    // 0.05-0.2 for screenshots/drawings. We consider anything below
    // ~0.15 as "likely already optimized with a good tool."
    let compression_assessment = if compression_ratio < 0.15 {
        CompressionAssessment::Optimal
    } else {
        // Rough estimate: zenpng at high effort can typically achieve
        // 10-30% better compression than average tools
        let estimated_saving = match compression_ratio {
            r if r > 0.8 => 25.0, // Poorly compressed — big gains likely
            r if r > 0.5 => 15.0, // Average compression
            r if r > 0.3 => 8.0,  // Decent compression
            _ => 3.0,             // Already pretty good
        };
        CompressionAssessment::Improvable {
            estimated_saving_pct: estimated_saving,
        }
    };

    // Build recommendations
    let mut recommendations = Vec::new();

    if inp.interlaced {
        recommendations.push(Recommendation::RemoveInterlacing);
    }

    if inp.color_type == ColorType::Rgba && !inp.has_trns {
        // Could potentially drop alpha if all pixels are opaque
        // (we can't verify without decoding, so this is a suggestion)
        recommendations.push(Recommendation::DropUnusedAlpha);
    }

    if inp.bit_depth == 16 {
        recommendations.push(Recommendation::ReduceBitDepth);
    }

    if recommendations.is_empty()
        && matches!(compression_assessment, CompressionAssessment::Optimal)
    {
        recommendations.push(Recommendation::AlreadyOptimal);
    }

    PngProbe {
        width: inp.width,
        height: inp.height,
        color_type: inp.color_type,
        bit_depth: inp.bit_depth,
        has_alpha: inp.has_alpha,
        interlaced: inp.interlaced,
        sequence: inp.sequence,
        palette_size: inp.palette_size,
        creating_tool: inp.creating_tool,
        source_gamma: inp.source_gamma,
        srgb_intent: inp.srgb_intent,
        chromaticities: inp.chromaticities,
        compressed_data_size: inp.idat_total,
        raw_data_size,
        compression_ratio,
        compression_assessment,
        recommendations,
    }
}

impl PngProbe {
    /// Construct a `PngProbe` from decoder-produced [`crate::decode::PngInfo`]
    /// without a second chunk-level scan.
    ///
    /// `PngInfo` already carries every input the probe heuristics need
    /// (dimensions, color type, bit depth, interlace, alpha/sequence,
    /// palette size, compressed data size, creating-tool). This entry point
    /// is used inside the main decode path to avoid redoing the work that
    /// [`probe`] performs on its own. External callers that only have
    /// raw PNG bytes should keep using [`probe`].
    pub fn from_info(info: &crate::decode::PngInfo) -> Self {
        let color_type = info.color_type;
        // tRNS presence can be inferred: `has_alpha` is set when the color
        // type has intrinsic alpha (GrayscaleAlpha/Rgba) or when a tRNS chunk was observed.
        let intrinsic_alpha = matches!(color_type, ColorType::GrayscaleAlpha | ColorType::Rgba);
        let has_trns = info.has_alpha && !intrinsic_alpha;
        assemble_probe(ProbeInputs {
            width: info.width,
            height: info.height,
            color_type,
            bit_depth: info.bit_depth,
            has_alpha: info.has_alpha,
            has_trns,
            interlaced: info.interlaced,
            sequence: info.sequence.clone(),
            palette_size: info.palette_size.unwrap_or(0),
            creating_tool: info.creating_tool.clone(),
            source_gamma: info.source_gamma,
            srgb_intent: info.srgb_intent,
            chromaticities: info.chromaticities,
            idat_total: info.compressed_data_size,
        })
    }

    /// Whether re-encoding is likely to produce a smaller file.
    pub fn is_improvable(&self) -> bool {
        matches!(
            self.compression_assessment,
            CompressionAssessment::Improvable { .. }
        )
    }

    /// Recommended zenpng compression effort for re-encoding.
    ///
    /// Returns a higher effort level when the source is already well-compressed
    /// (need to work harder to beat it), and lower effort when the source
    /// is poorly compressed (easy wins available at any effort).
    pub fn recommended_effort(&self) -> u32 {
        match self.compression_ratio {
            r if r > 0.7 => 7,  // Poorly compressed — even low effort wins
            r if r > 0.4 => 13, // Average — balanced effort
            r if r > 0.2 => 19, // Well compressed — need high effort
            _ => 27,            // Very well compressed — need crush level
        }
    }

    /// Bits per pixel (all channels combined).
    ///
    /// PNG24 = 24, PNG32 = 32, PNG48 = 48, PNG64 = 64,
    /// indexed = 8 (1/2/4/8 depending on bit depth),
    /// grayscale = 8 or 16.
    pub fn bits_per_pixel(&self) -> u16 {
        self.color_type.channels() as u16 * self.bit_depth as u16
    }
}

impl zencodec::decode::SourceEncodingDetails for PngProbe {
    fn source_generic_quality(&self) -> Option<f32> {
        None
    }

    fn is_lossless(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_probe_too_short() {
        assert_eq!(probe(&[]).unwrap_err().error(), &ProbeError::TooShort);
        assert_eq!(probe(&[0; 7]).unwrap_err().error(), &ProbeError::TooShort);
    }

    #[test]
    fn test_probe_not_png() {
        assert_eq!(probe(&[0; 32]).unwrap_err().error(), &ProbeError::NotPng);
    }

    #[test]
    fn test_color_type_channels() {
        assert_eq!(ColorType::Grayscale.channels(), 1);
        assert_eq!(ColorType::Rgb.channels(), 3);
        assert_eq!(ColorType::Indexed.channels(), 1);
        assert_eq!(ColorType::GrayscaleAlpha.channels(), 2);
        assert_eq!(ColorType::Rgba.channels(), 4);
    }
}
