//! PNG encoding and decoding with zencodec trait integration.
//!
//! Uses `zenflate` for both compression and decompression, typed pixel buffers
//! (`zenpixels`), metadata roundtrip (ICC/EXIF/XMP/PNG chunks), lossless
//! pre-indexed encoding (`PLTE` + `tRNS`), and optional palette quantization
//! via `zenquant`.
//!
//! # Quick start
//!
//! ```no_run
//! use zenpng::{decode, encode_rgb8, PngDecoderConfig, PngEncoderConfig};
//!
//! // Decode (safe defaults: 120 MP / 4 GiB)
//! let data: &[u8] = &[]; // your PNG bytes
//! let output = decode(data)?;
//! println!("{}x{}", output.info.width, output.info.height);
//!
//! // Encode RGB8 bytes directly
//! let encoded = encode_rgb8(8, 8, &[0u8; 192])?;
//!
//! // Custom config + per-call request
//! let strict = PngDecoderConfig::strict().decode_request().decode(encoded.data())?;
//! let _ = (strict, PngEncoderConfig::default());
//! # Ok::<(), whereat::At<zenpng::PngError>>(())
//! ```
//!
//! # zencodec traits
//!
//! [`PngEncoderConfig`] implements [`zencodec::encode::EncoderConfig`] and
//! [`PngDecoderConfig`] implements [`zencodec::decode::DecoderConfig`] for
//! multi-codec dispatchers.

#![forbid(unsafe_code)]

extern crate alloc;
extern crate std;

whereat::define_at_crate_info!();

#[cfg(not(target_arch = "wasm32"))]
mod affinity;
mod alloc_util;
mod chunk;
mod codec;
mod decode;
mod decoder;
/// PNG source analysis, compression assessment, and re-encoding recommendations.
pub mod detect;
mod encode;
mod encoder;
mod error;
mod gamut;
/// Calibrated encode/decode resource estimation (peak memory + time).
pub mod heuristics;
mod indexed;
/// Cross-codec uniformity bundle (`__expert`-gated). Mirrors
/// `zenjpeg`'s `InternalParams` so external pipelines (calibration
/// sweeps, picker training) can drive every codec the same way. See
/// [`internal_params::InternalParams`] and
/// [`PngEncoderConfig::with_internal_params`].
#[cfg(feature = "__expert")]
pub mod internal_params;
#[cfg(feature = "inventory")]
mod inventory;
mod optimize;
mod pixel;
mod quantize;
mod resolved_state;
mod simd;
mod types;

/// Sweep-plan construction over the encoder knob space (variant-
/// generation playbook; see `zenjpeg/docs/VARIANT_GENERATION.md`).
/// The entire curated space is trial-class (lossless).
pub mod sweep;
// #[cfg(feature = "zennode")]
// pub mod zennode_defs;

pub use crate::chunk::{
    AncillaryChunk, AncillaryChunks, AncillaryPosition, OwnedAncillaryChunk, ancillary_chunks,
};
pub use codec::{
    PngAnimationFrameDecoder, PngAnimationFrameEncoder, PngCustomParams, PngDecodeJob, PngDecoder,
    PngEncodeJob, PngEncoder, PngRowEncoder,
};
pub use decode::{
    ApngDecodeOutput, ApngFrame, ApngFrameInfo, DecodeRequest, DecoderConfig, PhysUnit,
    PngBackground, PngChromaticities, PngDecodeOutput, PngDecoderConfig, PngInfo, PngTime,
    PngWarning, SignificantBits, TextChunk, decode, decode_apng, decode_rgba8, probe,
};
pub use detect::ColorType;
pub use encode::{
    ApngFrameInput, DowncastFlags, EncodeRequest, EncoderConfig, PngEncoderConfig, encode,
    encode_indexed, encode_rgb8, encode_rgba8,
};
pub use encoder::metadata::PngMetadata;
pub use error::PngError;
pub use indexed::{IndexedBitDepth, IndexedImage, Palette, PaletteRef, QualityGate};
#[cfg(feature = "__expert")]
pub use internal_params::InternalParams;
#[cfg(feature = "imagequant")]
pub use quantize::ImagequantQuantizer;
#[cfg(feature = "__quantette")]
#[doc(hidden)]
pub use quantize::QuantetteQuantizer;
#[cfg(feature = "quantize")]
pub use quantize::ZenquantQuantizer;
#[cfg(any(feature = "quantize", feature = "imagequant", feature = "__quantette"))]
pub use quantize::default_quantizer;
pub use quantize::{MultiFrameOutput, QuantizeOutput, Quantizer};

pub use types::{Compression, EncodedPng, QuantizeQuality};

#[cfg(feature = "_dev")]
#[doc(hidden)]
pub use crate::encode::{encode_rgb8_with_stats, encode_rgba8_with_stats};
#[cfg(feature = "_dev")]
#[doc(hidden)]
pub use crate::encoder::{PhaseStat, PhaseStats};
#[cfg(feature = "_dev")]
#[doc(hidden)]
pub fn __bench_unfilter_row(filter_type: u8, row: &mut [u8], prev: &[u8], bpp: usize) {
    simd::bench_unfilter_row(filter_type, row, prev, bpp);
}

/// `iDOT` parallel decode counters: `(completed, fell_back)` since start.
#[cfg(feature = "_dev")]
#[doc(hidden)]
pub fn __idot_stats() -> (usize, usize) {
    use core::sync::atomic::Ordering::Relaxed;
    let s = &decoder::idot::STATS;
    (s[0].load(Relaxed), s[1].load(Relaxed))
}

/// Lower the `iDOT` per-worker size threshold (bytes of filtered data; 0
/// restores the default) so tiny test images take the parallel path.
/// Process-wide; for tests and benchmarks only.
#[cfg(feature = "_dev")]
#[doc(hidden)]
pub fn __set_idot_min_bytes(bytes: usize) {
    decoder::idot::MIN_BYTES_OVERRIDE.store(bytes, core::sync::atomic::Ordering::Relaxed);
}

/// Lower the two-thread decode pipeline's size threshold (bytes of filtered
/// data; 0 restores the per-format default) so small test images take it.
/// Process-wide; for tests and benchmarks only.
#[cfg(feature = "_dev")]
#[doc(hidden)]
pub fn __set_pipeline_min_bytes(bytes: usize) {
    decoder::pipeline::MIN_BYTES_OVERRIDE.store(bytes, core::sync::atomic::Ordering::Relaxed);
}

/// Two-thread pipelined decodes started on the calling thread.
#[cfg(feature = "_dev")]
#[doc(hidden)]
pub fn __pipeline_runs() -> usize {
    decoder::pipeline::RUNS.with(|r| r.get())
}

/// Benchmarking access to the SIMD downcast predicates. Public via `_dev`
/// only; the names are unstable. See `benches/scan_predicates.rs`.
#[cfg(feature = "_dev")]
#[doc(hidden)]
pub mod __bench_scan {
    pub use crate::simd::scan::{
        FusedRequest, FusedResult, alpha_is_binary_rgba8, bit_replication_lossless_be16,
        fused_predicates_rgba8, fused_predicates_rgba8_cg, is_grayscale_rgb8, is_grayscale_rgba8,
        is_opaque_rgba8,
    };

    // Hand-written scalar references for benchmarking. Match the
    // semantics of the SIMD predicates exactly so the bench is
    // apples-to-apples — only the dispatch differs.

    pub fn scalar_is_opaque_rgba8(rgba: &[u8]) -> bool {
        let mut i = 0;
        while i + 4 <= rgba.len() {
            if rgba[i + 3] != 255 {
                return false;
            }
            i += 4;
        }
        true
    }

    pub fn scalar_is_grayscale_rgba8(rgba: &[u8]) -> bool {
        let mut i = 0;
        while i + 4 <= rgba.len() {
            if rgba[i] != rgba[i + 1] || rgba[i + 1] != rgba[i + 2] {
                return false;
            }
            i += 4;
        }
        true
    }

    pub fn scalar_alpha_is_binary_rgba8(rgba: &[u8]) -> bool {
        let mut i = 0;
        while i + 4 <= rgba.len() {
            let a = rgba[i + 3];
            if a != 0 && a != 255 {
                return false;
            }
            i += 4;
        }
        true
    }

    pub fn scalar_is_grayscale_rgb8(rgb: &[u8]) -> bool {
        let mut i = 0;
        while i + 3 <= rgb.len() {
            if rgb[i] != rgb[i + 1] || rgb[i + 1] != rgb[i + 2] {
                return false;
            }
            i += 3;
        }
        true
    }

    pub fn scalar_bit_replication_lossless_be16(be: &[u8]) -> bool {
        be.as_chunks::<2>().0.iter().all(|p| p[0] == p[1])
    }

    pub fn scalar_fused_predicates_rgba8(rgba: &[u8], req: FusedRequest) -> FusedResult {
        let mut o = req.check_opaque;
        let mut g = req.check_grayscale;
        let mut b = req.check_binary_alpha;
        let mut i = 0;
        while i + 4 <= rgba.len() && (o | g | b) {
            let r = rgba[i];
            let gg = rgba[i + 1];
            let bb = rgba[i + 2];
            let a = rgba[i + 3];
            if o && a != 255 {
                o = false;
            }
            if g && (r != gg || gg != bb) {
                g = false;
            }
            if b && a != 0 && a != 255 {
                b = false;
            }
            i += 4;
        }
        FusedResult {
            is_opaque: o,
            is_grayscale: g,
            is_binary_alpha: b,
        }
    }
}

#[cfg(feature = "metadata-rewrite")]
pub mod metadata;

#[cfg(test)]
#[path = "../examples/support/pixels.rs"]
mod pixel_conversion;
