//! Canonical PNG encode settings shared by operating points and sweeps.

use core::hash::{Hash, Hasher};

use crate::EncodeConfig;

#[derive(Clone, Copy, Hash)]
pub(crate) enum PaletteBackend {
    Imagequant,
    Zenquant,
    Quantette,
}

impl PaletteBackend {
    // Keep the feature priority aligned with quantize::default_quantizer.
    pub(crate) const fn for_quality_gate() -> Option<Self> {
        if cfg!(feature = "quantize") {
            Some(Self::Zenquant)
        } else if cfg!(feature = "imagequant") {
            Some(Self::Imagequant)
        } else if cfg!(feature = "quantette") {
            Some(Self::Quantette)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Hash)]
pub(crate) enum PaletteMode {
    Native,
    QualityGated {
        backend: PaletteBackend,
        mpe_bits: u32,
        buffered_rows: bool,
    },
    Forced {
        backend: PaletteBackend,
        max_colors: u16,
    },
}

pub(crate) struct ResolvedState<'a> {
    config: &'a EncodeConfig,
    effort: u32,
    palette: PaletteMode,
}

impl<'a> ResolvedState<'a> {
    pub(crate) fn new(config: &'a EncodeConfig, effort: u32, palette: PaletteMode) -> Self {
        Self {
            config,
            effort,
            palette,
        }
    }

    pub(crate) fn decode_segments(&self) -> u32 {
        match self.config.decode_segments {
            0 | 1 => 0,
            _ if self.effort == 0 => 0,
            count => count.min(crate::encoder::segments::MAX_WRITTEN_SEGMENTS as u32),
        }
    }

    /// Identity within one image, job metadata, output route and deadline.
    /// The integer rung and iDOT request stand in for their API spellings.
    /// Parallelism and worker caps are byte-neutral for a completed search.
    pub(crate) fn fingerprint(&self) -> u64 {
        self.fingerprint_with(())
    }

    /// An explicit experimental override may supply a domain-tagged suffix.
    pub(crate) fn fingerprint_with(&self, extension: impl Hash) -> u64 {
        let EncodeConfig {
            compression: _,
            filter,
            parallel: _,
            preserve_transparent_rgb,
            source_gamma,
            srgb_intent,
            chromaticities,
            cicp,
            content_light_level,
            content_light_level_raw,
            mastering_display,
            mastering_display_raw,
            near_lossless_bits,
            max_threads: _,
            pixels_per_unit_x,
            pixels_per_unit_y,
            phys_unit,
            text_chunks,
            last_modified,
            decode_segments: _,
            downcast,
            unknown_chunks,
            ..
        } = self.config;

        let mut hash = Fnv64(0xcbf2_9ce4_8422_2325);
        self.effort.hash(&mut hash);
        crate::encoder::compress::uses_zopfli(self.effort).hash(&mut hash);
        filter.hash(&mut hash);
        downcast.hash(&mut hash);
        preserve_transparent_rgb.hash(&mut hash);
        near_lossless_bits.hash(&mut hash);
        self.decode_segments().hash(&mut hash);
        self.palette.hash(&mut hash);
        source_gamma.hash(&mut hash);
        srgb_intent.hash(&mut hash);
        chromaticities.hash(&mut hash);
        cicp.map(|c| {
            (
                c.color_primaries,
                c.transfer_characteristics,
                c.matrix_coefficients,
                c.full_range,
            )
        })
        .hash(&mut hash);
        content_light_level.hash(&mut hash);
        content_light_level_raw
            .map(|[max_cll, max_fall]| (max_cll, max_fall))
            .hash(&mut hash);
        mastering_display
            .map(|m| {
                (
                    m.primaries_xy.map(|xy| xy.map(f32::to_le_bytes)),
                    m.white_point_xy.map(f32::to_le_bytes),
                    m.max_luminance.to_bits(),
                    m.min_luminance.to_bits(),
                )
            })
            .hash(&mut hash);
        mastering_display_raw.hash(&mut hash);
        pixels_per_unit_x.hash(&mut hash);
        pixels_per_unit_y.hash(&mut hash);
        phys_unit.hash(&mut hash);
        last_modified.hash(&mut hash);

        // The writer always emits uncompressed text. The `compressed` flag
        // records the source chunk's representation.
        text_chunks.len().hash(&mut hash);
        for chunk in text_chunks {
            chunk.keyword.hash(&mut hash);
            chunk.text.hash(&mut hash);
        }
        unknown_chunks.len().hash(&mut hash);
        for chunk in unknown_chunks {
            chunk.tag.hash(&mut hash);
            chunk.data.hash(&mut hash);
            core::mem::discriminant(&chunk.position).hash(&mut hash);
        }
        extension.hash(&mut hash);
        hash.finish()
    }
}

// Retain the sweep's FNV-1a algorithm. Normalize integer byte order and
// collection lengths so the same Hash inputs work on different targets.
struct Fnv64(u64);

impl Hasher for Fnv64 {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn write_u16(&mut self, value: u16) {
        self.write(&value.to_le_bytes());
    }

    fn write_u32(&mut self, value: u32) {
        self.write(&value.to_le_bytes());
    }

    fn write_u64(&mut self, value: u64) {
        self.write(&value.to_le_bytes());
    }

    fn write_usize(&mut self, value: usize) {
        self.write_u64(value as u64);
    }

    fn write_isize(&mut self, value: isize) {
        self.write_i64(value as i64);
    }
}
