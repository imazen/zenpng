//! Core types for PNG encoding configuration.
//!
//! These are zenpng's own types, independent of the `png` crate backend.

/// PNG compression effort.
///
/// Controls the trade-off between encoding speed and output file size.
/// Higher effort produces smaller files but takes longer.
///
/// Against zenpng before the 2026-10-06 encoder work (median, 1024 px):
/// `Fast` is 1.7x faster and 6% smaller, `Balanced` 5% faster and 4.3%
/// smaller, `High` 0.5% smaller but 1.5x slower (see the crate README).
/// Use [`Effort`](Self::Effort) for fine-grained control between presets.
///
/// | Preset | Effort | Description |
/// |---------|--------|-------------|
/// | `None` | 0 | Uncompressed |
/// | `Fastest` | 1 | Paeth filter, zenflate png(1) |
/// | `Turbo` | 2 | Paeth or MinSum (screened), png(2) |
/// | `Fast` | 7 | Paeth or MinSum, png(12) |
/// | `Balanced` | 13 | None, Paeth or MinSum (screened at png(10)), near-optimal png(24) |
/// | `Thorough` | 17 | Balanced's screen, png(26)/png(28) + brute-force rows |
/// | `High` | 19 | Thorough + png(30), wider brute-force |
/// | `Aggressive` | 22 | + 9 strategies (best 3 refined), recompression, fork brute-force |
/// | `Intense` | 24 | + beam search, full brute-force sweep |
/// | `Crush` | 27 | + wider fork/beam, adaptive fork, 5 candidates refined |
/// | `Maniac` | 30 | + block brute-force, 9 candidates refined |
/// | `Brag` | 31 | Full pipeline + built-in FullOptimal recompression |
/// | `Minutes` | 200 | Full pipeline + 184 peak FullOptimal iterations |
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Compression {
    /// No compression (uncompressed DEFLATE blocks). Maximum speed, maximum size.
    None,
    /// Fastest compression. Paeth filter with zenflate's png(1) (literals and
    /// zero runs); faster and smaller than the `png` crate's `Fast`.
    Fastest,
    /// Turbo compression. Paeth or MinSum, whichever compresses smaller,
    /// with png(2).
    Turbo,
    /// Fast compression. Paeth or MinSum with png(12).
    Fast,
    /// Balanced compression (default). None, Paeth or MinSum, whichever
    /// compresses smallest at png(10), with near-optimal DEFLATE (png(19)).
    /// Unfiltered rows win on line art, documents and screenshots.
    #[default]
    Balanced,
    /// Thorough compression. Balanced's screen with png(26) and png(28) plus
    /// brute-force row filtering.
    Thorough,
    /// High compression. Thorough plus png(30) and wider brute-force.
    High,
    /// Aggressive compression. Nine filter strategies (the best three
    /// refined), NearOptimal recompression and fork brute-force.
    Aggressive,
    /// Intense compression. Aggressive plus beam search and the full
    /// brute-force filter sweep.
    Intense,
    /// Ultra compression. Intense plus wider fork and beam searches,
    /// adaptive fork, and five candidates refined.
    Crush,
    /// Maximum standard-pipeline compression: Crush plus block brute-force
    /// and all nine candidates refined.
    Maniac,
    /// SOTA compression. Full Maniac pipeline plus zenflate's built-in
    /// Zopfli-beating FullOptimal recompression (always available, no external
    /// feature flag required).
    Brag,
    /// Extreme compression with FullOptimal recompression (184 peak iterations).
    /// Runs the full Maniac pipeline plus iterative forward-DP DEFLATE
    /// parsing. Expect minutes per megapixel. Produces the smallest
    /// possible output (always available, no external feature flag required).
    Minutes,
    /// Explicit effort level (0-200).
    ///
    /// Provides fine-grained control between the named presets. Named presets
    /// are equivalent to specific effort values (e.g., `Balanced` = `Effort(13)`).
    ///
    /// Effort 0-30 uses zenflate's standard compression strategies (up to
    /// multi-trajectory NearOptimal at 30).
    /// Effort 31-200 adds zenflate's built-in Zopfli-beating FullOptimal
    /// recompression (ramping smoothly from 3 iterations at 31 to 15 at 43,
    /// peak exact dual-trajectory scoring from 60, and 184 iterations at 200).
    Effort(u32),
}

impl Compression {
    /// Get the effort level for this compression setting.
    #[must_use]
    pub fn effort(self) -> u32 {
        match self {
            Compression::None => 0,
            Compression::Fastest => 1,
            Compression::Turbo => 2,
            Compression::Fast => 7,
            Compression::Balanced => 13,
            Compression::Thorough => 17,
            Compression::High => 19,
            Compression::Aggressive => 22,
            Compression::Intense => 24,
            Compression::Crush => 27,
            Compression::Maniac => 30,
            Compression::Brag => 31,
            Compression::Minutes => 200,
            Compression::Effort(e) => e.min(200),
        }
    }
}

/// Quality preset for lossy palette quantization via [`crate::ZenquantQuantizer`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum QuantizeQuality {
    /// Fastest quantization with good visual quality.
    Fast,
    /// Balanced speed and perceptual quality (default).
    #[default]
    Balanced,
    /// Highest perceptual quality.
    Best,
}

/// Output of a completed PNG / APNG encode operation.
///
/// Returned by all one-shot encode entry points ([`crate::encode`],
/// [`crate::encode_rgba8`], [`crate::encode_rgb8`], [`crate::encode_indexed`],
/// and [`crate::EncodeRequest`]).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct EncodedPng {
    data: alloc::vec::Vec<u8>,
    indexed: bool,
    quality_loss: Option<f64>,
    mpe_score: Option<f32>,
    ssim2_estimate: Option<f32>,
    butteraugli_estimate: Option<f32>,
}

impl EncodedPng {
    pub(crate) fn new(data: alloc::vec::Vec<u8>, indexed: bool) -> Self {
        Self {
            data,
            indexed,
            quality_loss: None,
            mpe_score: None,
            ssim2_estimate: None,
            butteraugli_estimate: None,
        }
    }

    #[cfg(any(feature = "quantize", feature = "imagequant", feature = "__quantette"))]
    pub(crate) fn with_metrics(
        data: alloc::vec::Vec<u8>,
        indexed: bool,
        quality_loss: f64,
        mpe_score: Option<f32>,
        ssim2_estimate: Option<f32>,
        butteraugli_estimate: Option<f32>,
    ) -> Self {
        Self {
            data,
            indexed,
            quality_loss: Some(quality_loss),
            mpe_score,
            ssim2_estimate,
            butteraugli_estimate,
        }
    }

    /// Encoded PNG bytes.
    #[inline]
    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Length of the encoded PNG in bytes.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// Whether the encoded PNG buffer is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Consume this output and return the encoded byte buffer.
    #[inline]
    #[must_use]
    pub fn into_vec(self) -> alloc::vec::Vec<u8> {
        self.data
    }

    /// Whether the encoded PNG uses indexed (palette) color (`color_type == 3`).
    #[inline]
    #[must_use]
    pub const fn is_indexed(&self) -> bool {
        self.indexed
    }

    /// Mean OKLab ΔE between original and quantized pixels, if computed
    /// (populated by auto-quantized encodes; `Some(0.0)` for exact palettes).
    #[inline]
    #[must_use]
    pub const fn quality_loss(&self) -> Option<f64> {
        self.quality_loss
    }

    /// Masked perceptual error score (lower = better), if computed.
    #[inline]
    #[must_use]
    pub const fn mpe_score(&self) -> Option<f32> {
        self.mpe_score
    }

    /// Estimated SSIMULACRA2 score (`0..=100`, higher = better), if computed.
    #[inline]
    #[must_use]
    pub const fn ssim2_estimate(&self) -> Option<f32> {
        self.ssim2_estimate
    }

    /// Estimated butteraugli distance (lower = better), if computed.
    #[inline]
    #[must_use]
    pub const fn butteraugli_estimate(&self) -> Option<f32> {
        self.butteraugli_estimate
    }
}

impl AsRef<[u8]> for EncodedPng {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}
