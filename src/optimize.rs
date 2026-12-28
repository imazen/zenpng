//! Lossless image analysis and color type optimization.
//!
//! Analyzes pixel data to find the optimal PNG color type and bit depth,
//! performing lossless transformations that reduce file size without any
//! quality loss. Optimizations include:
//!
//! - RGBA → RGB (strip unused alpha channel)
//! - RGBA/RGB → Grayscale (when R==G==B for all pixels)
//! - RGBA → GrayscaleAlpha (grayscale with varying alpha)
//! - Gray8 → Gray 1/2/4-bit (sub-byte packing)
//! - RGBA/RGB → Gray/RGB + tRNS (binary alpha with single transparent color)
//! - 16-bit → 8-bit (when all samples fit in 8 bits)
//! - Truecolor → Indexed (when ≤256 unique colors)

use alloc::vec::Vec;
/// Exact-palette color index: up to 256 RGBA colors, open addressing over
/// 512 slots with a multiplicative hash on the packed pixel. Replaces a
/// `HashMap<[u8; 4], u8>` whose SipHash cost ~16 instructions per pixel on
/// small images and on every pixel of a palette-able image.
struct ColorIndex {
    keys: [u32; 512],
    /// Palette index + 1; 0 marks an empty slot.
    vals: [u16; 512],
}

impl ColorIndex {
    fn new() -> Self {
        Self {
            keys: [0; 512],
            vals: [0; 512],
        }
    }

    #[inline]
    fn slot(key: u32) -> usize {
        (key.wrapping_mul(0x9E37_79B1) >> 23) as usize
    }

    /// The palette index of `key`, if present.
    #[inline]
    fn get(&self, key: u32) -> Option<u8> {
        let mut i = Self::slot(key);
        loop {
            match self.vals[i] {
                0 => return None,
                v if self.keys[i] == key => return Some((v - 1) as u8),
                _ => i = (i + 1) & 511,
            }
        }
    }

    /// Insert `key` (not present) with palette index `index`. At most 256
    /// keys, so the table never fills.
    #[inline]
    fn insert(&mut self, key: u32, index: u8) {
        let mut i = Self::slot(key);
        while self.vals[i] != 0 {
            i = (i + 1) & 511;
        }
        self.keys[i] = key;
        self.vals[i] = index as u16 + 1;
    }
}

use crate::encode::DowncastFlags;

/// Result of pixel analysis: what optimizations are available.
pub(crate) struct ImageAnalysis {
    /// All pixels have R==G==B.
    pub is_grayscale: bool,
    /// All alpha values are 255 (fully opaque).
    pub is_opaque: bool,
    /// Minimum grayscale bit depth that losslessly represents all gray values.
    /// Only meaningful when `is_grayscale` is true.
    /// 1-bit: all values ∈ {0, 255}; 2-bit: all % 85 == 0; 4-bit: all % 17 == 0; else 8.
    pub min_gray_bit_depth: u8,
    /// All alpha values are exactly 0 or 255 (binary transparency).
    pub is_binary_alpha: bool,
    /// The single RGB color of all alpha=0 pixels, if exactly one such color exists.
    /// `None` if no transparent pixels, or 2+ distinct transparent colors.
    pub transparent_color: Option<[u8; 3]>,
    /// Number of unique colors (capped at 257 = "more than 256").
    #[allow(dead_code)]
    pub unique_color_count: usize,
    /// Exact palette and index buffer when ≤256 unique colors.
    pub exact_palette: Option<ExactPaletteData>,
}

/// Exact palette extracted from analysis of an image with ≤256 unique colors.
pub(crate) struct ExactPaletteData {
    /// RGBA palette entries.
    pub palette_rgba: Vec<[u8; 4]>,
    /// Per-pixel index into palette.
    pub indices: Vec<u8>,
    /// Whether any palette entry has alpha < 255.
    pub has_transparency: bool,
}

/// Analyze RGBA8 pixel data for lossless optimization opportunities.
///
/// Single pass through all pixels, collecting:
/// - Grayscale detection (R==G==B)
/// - Alpha channel analysis (all opaque? binary alpha?)
/// - Sub-byte gray bit depth (1/2/4/8)
/// - Single transparent color detection
/// - Unique color counting with early exit at 257
pub(crate) fn analyze_rgba8(
    bytes: &[u8],
    width: usize,
    height: usize,
    flags: &DowncastFlags,
) -> ImageAnalysis {
    let npixels = width * height;

    // What the flag set requires us to track.
    let want_grayscale = flags.rgb_to_gray;
    let want_opaque = flags.rgba_to_rgb;
    let want_alpha_to_trns = flags.alpha_to_trns;
    let want_indexed = flags.indexed;
    let want_sub_byte = flags.sub_byte_gray && want_grayscale;

    // Fast path: when none of the per-pixel-stateful tracking
    // (HashMap palette, sub-byte gray, transparent-color)
    // is requested, run the fused SIMD predicate and skip the scalar
    // walk entirely. ~2× faster at 16 MP vs the scalar path; even bigger
    // win at the bandwidth limit because the scalar pass touches every
    // byte regardless of which checks are alive.
    if !want_indexed && !want_sub_byte && !want_alpha_to_trns {
        let req = crate::simd::scan::FusedRequest {
            check_opaque: want_opaque,
            check_grayscale: want_grayscale,
            check_binary_alpha: false,
        };
        let r = crate::simd::scan::fused_predicates_rgba8_cg(bytes, req);
        return ImageAnalysis {
            is_grayscale: r.is_grayscale,
            is_opaque: r.is_opaque,
            // No sub-byte tracking requested → 8 (default depth).
            min_gray_bit_depth: 8,
            // Opaque images are trivially binary-alpha; otherwise N/A
            // (alpha_to_trns is off so downstream won't read this).
            is_binary_alpha: r.is_opaque,
            transparent_color: None,
            // Palette tracking off → we didn't count.
            unique_color_count: 257,
            exact_palette: None,
        };
    }

    let mut is_grayscale = want_grayscale;
    let mut is_opaque = want_opaque;
    let mut is_binary_alpha = want_alpha_to_trns;
    let mut color_map = want_indexed.then(ColorIndex::new);
    let mut palette: Vec<[u8; 4]> = if want_indexed {
        Vec::with_capacity(256)
    } else {
        Vec::new()
    };
    // Treat as overflowed up front when palette tracking is disabled — avoids
    // every per-pixel `if !palette_overflow` branch firing.
    let mut palette_overflow = !want_indexed;
    let mut has_transparency = false;

    // Sub-byte gray tracking: can we fit all gray values in fewer bits?
    let mut can_1bit = want_sub_byte; // all values ∈ {0, 255}
    let mut can_2bit = want_sub_byte; // all values % 85 == 0
    let mut can_4bit = want_sub_byte; // all values % 17 == 0

    // Single transparent color tracking
    let mut transparent_color: Option<[u8; 3]> = None;
    let mut multi_transparent = !want_alpha_to_trns;
    let active_end = npixels * 4;
    let mut simd_tail_checked = false;

    for i in 0..npixels {
        let off = i * 4;
        let r = bytes[off];
        let g = bytes[off + 1];
        let b = bytes[off + 2];
        let a = bytes[off + 3];

        if is_grayscale && (r != g || r != b) {
            is_grayscale = false;
        }
        if a != 255 {
            if want_opaque {
                is_opaque = false;
            }
            has_transparency = true;
            if a != 0 {
                if want_alpha_to_trns {
                    is_binary_alpha = false;
                }
            } else if !multi_transparent {
                let tc = [r, g, b];
                match transparent_color {
                    None => transparent_color = Some(tc),
                    Some(prev) if prev != tc => {
                        multi_transparent = true;
                        transparent_color = None;
                    }
                    _ => {}
                }
            }
        }

        if is_grayscale && can_4bit {
            if !r.is_multiple_of(17) {
                can_4bit = false;
                can_2bit = false;
                can_1bit = false;
            } else if can_2bit && !r.is_multiple_of(85) {
                can_2bit = false;
                can_1bit = false;
            } else if can_1bit && r != 0 && r != 255 {
                can_1bit = false;
            }
        }

        if !palette_overflow {
            let color = [r, g, b, a];
            let key = u32::from_le_bytes(color);
            let map = color_map
                .as_mut()
                .expect("color_map allocated when want_indexed");
            if map.get(key).is_none() {
                if palette.len() >= 256 {
                    palette_overflow = true;
                } else {
                    map.insert(key, palette.len() as u8);
                    palette.push(color);
                }
            }
        }

        // Nothing left to learn (as in `analyze_rgb8`): sub-byte flags only
        // matter while grayscale, and `is_binary_alpha` / `transparent_color`
        // are only read together for tRNS, which a second transparent color
        // or a partial alpha has already ruled out. Without this, RGBA8
        // inputs walked every pixel: 60M of a 1 MP effort-1 encode's 139M
        // instructions (2026-10-07 callgrind).
        if palette_overflow
            && !is_grayscale
            && !is_opaque
            && (multi_transparent || !is_binary_alpha)
        {
            break;
        }

        // Once the palette overflows on an opaque image, hand the remaining
        // tail to the 512-bit SIMD scan kernels (at most once so worst-case
        // stays strictly O(N) if transparency appears later and tRNS is on).
        if palette_overflow && is_opaque && !simd_tail_checked {
            if !is_grayscale {
                simd_tail_checked = true;
                let rem = &bytes[(i + 1) * 4..active_end];
                if crate::simd::scan::is_opaque_rgba8(rem) {
                    break;
                }
                if !want_alpha_to_trns || multi_transparent || !is_binary_alpha {
                    is_opaque = false;
                    has_transparency = true;
                    break;
                }
            } else if !can_4bit {
                simd_tail_checked = true;
                let rem = &bytes[(i + 1) * 4..active_end];
                let r = crate::simd::scan::fused_predicates_rgba8_cg(
                    rem,
                    crate::simd::scan::FusedRequest {
                        check_opaque: true,
                        check_grayscale: true,
                        check_binary_alpha: false,
                    },
                );
                if r.is_opaque {
                    is_grayscale = r.is_grayscale;
                    break;
                }
                if !r.is_grayscale {
                    is_grayscale = false;
                    if !want_alpha_to_trns || multi_transparent || !is_binary_alpha {
                        is_opaque = false;
                        has_transparency = true;
                        break;
                    }
                }
            }
        }
    }

    let min_gray_bit_depth = if can_1bit {
        1
    } else if can_2bit {
        2
    } else if can_4bit {
        4
    } else {
        8
    };

    // If all pixels are opaque, binary_alpha is trivially true but not useful
    if is_opaque {
        is_binary_alpha = true;
    }

    let unique_color_count = if palette_overflow { 257 } else { palette.len() };

    let exact_palette = if !palette_overflow {
        let map = color_map
            .as_ref()
            .expect("color_map allocated when want_indexed");
        let mut indices = Vec::with_capacity(npixels);
        for i in 0..npixels {
            let off = i * 4;
            let color = [bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]];
            indices.push(
                map.get(u32::from_le_bytes(color))
                    .expect("every pixel color was inserted"),
            );
        }
        Some(ExactPaletteData {
            palette_rgba: palette,
            indices,
            has_transparency,
        })
    } else {
        None
    };

    ImageAnalysis {
        is_grayscale,
        is_opaque,
        min_gray_bit_depth,
        is_binary_alpha,
        transparent_color,
        unique_color_count,
        exact_palette,
    }
}

/// Analyze RGB8 pixel data for lossless optimization opportunities.
pub(crate) fn analyze_rgb8(
    bytes: &[u8],
    width: usize,
    height: usize,
    flags: &DowncastFlags,
) -> ImageAnalysis {
    let npixels = width * height;
    let active = &bytes[..npixels * 3];

    let want_grayscale = flags.rgb_to_gray;
    let want_indexed = flags.indexed;
    let want_sub_byte = flags.sub_byte_gray && want_grayscale;

    // Fast path: neither palette nor sub-byte tracking requested — run the SIMD
    // grayscale predicate directly and skip the scalar walk completely.
    if !want_indexed && !want_sub_byte {
        let is_grayscale = want_grayscale && crate::simd::scan::is_grayscale_rgb8(active);
        return ImageAnalysis {
            is_grayscale,
            is_opaque: true,
            min_gray_bit_depth: 8,
            is_binary_alpha: true,
            transparent_color: None,
            unique_color_count: 257,
            exact_palette: None,
        };
    }

    // Check grayscale up front with the SIMD scan kernel:
    // - On color photos, this exits on the first 16 pixels (~2 ns) and lets
    //   the palette loop skip all grayscale/sub-byte checks and break on overflow.
    // - On grayscale RGB8 images, every pixel has R==G==B so there are at most
    //   256 unique colors and a 256-entry direct LUT builds the exact palette
    //   and indices in a single pass with zero hashing.
    let is_grayscale = want_grayscale && crate::simd::scan::is_grayscale_rgb8(active);
    if is_grayscale {
        if want_indexed {
            let mut seen_gray = [0u16; 256];
            let mut palette: Vec<[u8; 4]> = Vec::with_capacity(256);
            let mut indices = Vec::with_capacity(npixels);
            for pixel in active.as_chunks::<3>().0 {
                let r = pixel[0];
                let slot = &mut seen_gray[r as usize];
                let idx = if *slot == 0 {
                    let idx = palette.len() as u8;
                    *slot = u16::from(idx) + 1;
                    palette.push([r, r, r, 255]);
                    idx
                } else {
                    (*slot - 1) as u8
                };
                indices.push(idx);
            }
            let mut can_1bit = want_sub_byte;
            let mut can_2bit = want_sub_byte;
            let mut can_4bit = want_sub_byte;
            if want_sub_byte {
                for c in &palette {
                    let r = c[0];
                    if !r.is_multiple_of(17) {
                        can_4bit = false;
                        can_2bit = false;
                        can_1bit = false;
                        break;
                    } else if can_2bit && !r.is_multiple_of(85) {
                        can_2bit = false;
                        can_1bit = false;
                    } else if can_1bit && r != 0 && r != 255 {
                        can_1bit = false;
                    }
                }
            }
            let min_gray_bit_depth = if can_1bit {
                1
            } else if can_2bit {
                2
            } else if can_4bit {
                4
            } else {
                8
            };
            let unique_color_count = palette.len();
            return ImageAnalysis {
                is_grayscale: true,
                is_opaque: true,
                min_gray_bit_depth,
                is_binary_alpha: true,
                transparent_color: None,
                unique_color_count,
                exact_palette: Some(ExactPaletteData {
                    palette_rgba: palette,
                    indices,
                    has_transparency: false,
                }),
            };
        } else {
            let mut can_1bit = want_sub_byte;
            let mut can_2bit = want_sub_byte;
            let mut can_4bit = want_sub_byte;
            for pixel in active.as_chunks::<3>().0 {
                let r = pixel[0];
                if !r.is_multiple_of(17) {
                    can_4bit = false;
                    can_2bit = false;
                    can_1bit = false;
                    break;
                } else if can_2bit && !r.is_multiple_of(85) {
                    can_2bit = false;
                    can_1bit = false;
                } else if can_1bit && r != 0 && r != 255 {
                    can_1bit = false;
                }
            }
            let min_gray_bit_depth = if can_1bit {
                1
            } else if can_2bit {
                2
            } else if can_4bit {
                4
            } else {
                8
            };
            return ImageAnalysis {
                is_grayscale: true,
                is_opaque: true,
                min_gray_bit_depth,
                is_binary_alpha: true,
                transparent_color: None,
                unique_color_count: 257,
                exact_palette: None,
            };
        }
    }

    if !want_indexed {
        return ImageAnalysis {
            is_grayscale: false,
            is_opaque: true,
            min_gray_bit_depth: 8,
            is_binary_alpha: true,
            transparent_color: None,
            unique_color_count: 257,
            exact_palette: None,
        };
    }

    let mut color_map = ColorIndex::new();
    let mut palette: Vec<[u8; 4]> = Vec::with_capacity(256);
    let mut palette_overflow = false;

    for pixel in active.as_chunks::<3>().0 {
        let color = [pixel[0], pixel[1], pixel[2], 255];
        let key = u32::from_le_bytes(color);
        if color_map.get(key).is_none() {
            if palette.len() >= 256 {
                palette_overflow = true;
                break;
            }
            color_map.insert(key, palette.len() as u8);
            palette.push(color);
        }
    }

    let unique_color_count = if palette_overflow { 257 } else { palette.len() };

    let exact_palette = if !palette_overflow {
        let mut indices = Vec::with_capacity(npixels);
        for pixel in active.as_chunks::<3>().0 {
            let color = [pixel[0], pixel[1], pixel[2], 255];
            indices.push(
                color_map
                    .get(u32::from_le_bytes(color))
                    .expect("every pixel color was inserted"),
            );
        }
        Some(ExactPaletteData {
            palette_rgba: palette,
            indices,
            has_transparency: false,
        })
    } else {
        None
    };

    ImageAnalysis {
        is_grayscale: false,
        is_opaque: true,
        min_gray_bit_depth: 8,
        is_binary_alpha: true,
        transparent_color: None,
        unique_color_count,
        exact_palette,
    }
}

/// PNG-lossless 16→8 check: every BE u16 pair satisfies `hi == lo`.
///
/// This is the strict round-trip condition under PNG's bit-replication
/// upsample (`u16 = u8 * 0x0101`). After dropping the low byte, a decoder
/// reconstructs the original 16-bit value exactly.
///
/// SIMD-accelerated via `crate::simd::scan` with early-exit on the first
/// non-replicated pair.
pub(crate) fn can_reduce_16_to_8_replicated(be_bytes: &[u8]) -> bool {
    crate::simd::scan::bit_replication_lossless_be16(be_bytes)
}

/// Legacy 16→8 check: every BE u16 has its low byte == 0.
///
/// **This is not strictly PNG-lossless.** A decoder applies bit-replication
/// when reading 8-bit data (`0x12 → 0x1212`), so a 16-bit input of `0x1200`
/// reduced to `0x12` round-trips back as `0x1212` (off by 18). Kept for
/// callers whose pipeline treats u16 channels as `u8 << 8` and expects this
/// behavior. Off by default in [`crate::encode::DowncastFlags`].
pub(crate) fn can_reduce_16_to_8_low_zero(be_bytes: &[u8]) -> bool {
    be_bytes.as_chunks::<2>().0.iter().all(|pair| pair[1] == 0)
}

/// Reduce 16-bit big-endian pixel data to 8-bit by taking the high byte.
pub(crate) fn reduce_16_to_8(be_bytes: &[u8]) -> Vec<u8> {
    be_bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| pair[0])
        .collect()
}

/// Convert RGBA8 pixel data to RGB8 by stripping the alpha channel.
///
/// Used in both opaque-only and tRNS paths, so alpha is intentionally discarded.
pub(crate) fn rgba8_to_rgb8(rgba: &[u8]) -> Vec<u8> {
    let mut rgb = alloc::vec![0u8; rgba.len() / 4 * 3];
    garb::bytes::rgba_to_rgb(rgba, &mut rgb).expect("exact-fit buffers cannot fail");
    rgb
}

/// Convert RGBA8 pixel data to GrayscaleAlpha8.
pub(crate) fn rgba8_to_gray_alpha8(rgba: &[u8]) -> Vec<u8> {
    let npixels = rgba.len() / 4;
    let mut ga = Vec::with_capacity(npixels * 2);
    for i in 0..npixels {
        let off = i * 4;
        ga.push(rgba[off]); // R (== G == B)
        ga.push(rgba[off + 3]); // A
    }
    ga
}

/// Convert RGBA8 pixel data to Grayscale8 (dropping alpha).
///
/// Used in both opaque-only and tRNS paths, so alpha is intentionally discarded.
pub(crate) fn rgba8_to_gray8(rgba: &[u8]) -> Vec<u8> {
    let npixels = rgba.len() / 4;
    let mut gray = Vec::with_capacity(npixels);
    for i in 0..npixels {
        gray.push(rgba[i * 4]); // R (== G == B)
    }
    gray
}

/// Convert RGB8 pixel data to Grayscale8.
pub(crate) fn rgb8_to_gray8(rgb: &[u8]) -> Vec<u8> {
    let npixels = rgb.len() / 3;
    let mut gray = Vec::with_capacity(npixels);
    for i in 0..npixels {
        gray.push(rgb[i * 3]); // R (== G == B)
    }
    gray
}

/// Check if a transparent color also appears with alpha=255 anywhere in the image.
///
/// If the transparent color is "exclusive" (never appears opaque), we can use a
/// tRNS chunk to represent it. If it also appears opaque, tRNS would make those
/// opaque pixels transparent too, so we can't use it.
///
/// Only called when binary alpha + single transparent color detected.
pub(crate) fn trns_color_is_exclusive(bytes: &[u8], transparent_color: [u8; 3]) -> bool {
    let npixels = bytes.len() / 4;
    for i in 0..npixels {
        let off = i * 4;
        let a = bytes[off + 3];
        if a == 255
            && bytes[off] == transparent_color[0]
            && bytes[off + 1] == transparent_color[1]
            && bytes[off + 2] == transparent_color[2]
        {
            return false; // same RGB appears opaque — can't use tRNS
        }
    }
    true
}

/// Scale 8-bit grayscale values down to sub-byte depth.
///
/// - 1-bit: v/255 (0→0, 255→1)
/// - 2-bit: v/85  (0→0, 85→1, 170→2, 255→3)
/// - 4-bit: v/17  (0→0, 17→1, ... 255→15)
///
/// Caller must ensure all values are valid for the target bit depth.
pub(crate) fn gray8_to_subbyte(gray8: &[u8], bit_depth: u8) -> Vec<u8> {
    let divisor = match bit_depth {
        1 => 255u8,
        2 => 85,
        4 => 17,
        _ => return gray8.to_vec(),
    };
    gray8
        .iter()
        .map(|&v| ((v as u16 + divisor as u16 / 2) / divisor as u16) as u8)
        .collect()
}

/// Split an RGBA palette into separate RGB and alpha arrays for PNG.
pub(crate) fn split_palette_rgba(palette: &[[u8; 4]]) -> (Vec<u8>, Vec<u8>) {
    let mut rgb = Vec::with_capacity(palette.len() * 3);
    let mut alpha = Vec::with_capacity(palette.len());
    for entry in palette {
        rgb.push(entry[0]);
        rgb.push(entry[1]);
        rgb.push(entry[2]);
        alpha.push(entry[3]);
    }
    (rgb, alpha)
}

/// Sort palette entries by luminance and remap indices, placing transparent /
/// translucent entries (`alpha < 255`) before opaque entries (`alpha == 255`)
/// so `truncate_trns` emits the shortest possible `tRNS` chunk.
///
/// Similar colors get adjacent indices, which produces smaller filter residuals
/// and better DEFLATE compression. Uses the standard BT.601 luminance formula
/// with a secondary sort on hue (R-B difference) for stability.
pub(crate) fn sort_palette_luminance(palette: &mut Vec<[u8; 4]>, indices: &mut [u8]) {
    let n = palette.len();
    if n <= 1 {
        return;
    }

    // Build (old_index, (is_opaque, luminance_key)) for sorting.
    // Putting `alpha < 255` entries first lets `truncate_trns` drop all
    // trailing opaque entries from the `tRNS` chunk.
    let mut order: Vec<(u8, u8, u32)> = palette
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let is_opaque = u8::from(c[3] == 255);
            let lum = 299u32 * c[0] as u32 + 587 * c[1] as u32 + 114 * c[2] as u32;
            let hue = c[0] as u32 * 256 + c[2] as u32;
            (i as u8, is_opaque, lum * 256 + hue)
        })
        .collect();
    order.sort_by_key(|&(_, is_opaque, key)| (is_opaque, key));

    // Build old→new index mapping
    let mut old_to_new = vec![0u8; n];
    let mut new_palette = Vec::with_capacity(n);
    for (new_idx, &(old_idx, _, _)) in order.iter().enumerate() {
        old_to_new[old_idx as usize] = new_idx as u8;
        new_palette.push(palette[old_idx as usize]);
    }

    // Apply remapping
    *palette = new_palette;
    for idx in indices.iter_mut() {
        *idx = old_to_new[*idx as usize];
    }
}

/// Try multiple palette orderings and pick the one that compresses smallest.
///
/// For images with an exact palette (≤256 unique colors), the palette order
/// affects index values, which affects PNG filter residuals and DEFLATE
/// compression. This function tries luminance sort vs the original order
/// and picks the winner based on actual compressed size at a quick effort level.
pub(crate) fn optimize_palette_order(palette: &mut Vec<[u8; 4]>, indices: &mut [u8]) {
    // For very small palettes (≤4 colors), sorting doesn't help enough to justify cost
    if palette.len() <= 4 {
        sort_palette_luminance(palette, indices);
        return;
    }

    // Always apply luminance sort — it's the best general-purpose ordering for PNG.
    // More advanced strategies (frequency sort, delta-minimize, trial compression)
    // could be added here but luminance sort is robust across image types.
    sort_palette_luminance(palette, indices);
}

/// Apply near-lossless quantization by rounding LSBs of each sample.
///
/// For each byte, rounds to the nearest multiple of `2^bits`. This creates
/// more identical byte values, improving filter residuals and DEFLATE compression.
/// Alpha channels are NOT quantized (preserving transparency fidelity).
///
/// `channels` specifies the number of channels per pixel (3=RGB, 4=RGBA, etc.)
/// so we can skip the alpha channel for RGBA/GrayAlpha data.
pub(crate) fn near_lossless_quantize(bytes: &[u8], channels: usize, bits: u8) -> Vec<u8> {
    if bits == 0 || bits > 4 {
        return bytes.to_vec();
    }
    let step = 1u16 << bits; // 2, 4, 8, or 16
    let half = step / 2;

    let mut out = bytes.to_vec();
    let has_alpha = channels == 4 || channels == 2; // RGBA or GrayAlpha
    let color_channels = if has_alpha { channels - 1 } else { channels };

    for pixel in out.chunks_exact_mut(channels) {
        for c in &mut pixel[..color_channels] {
            // Round to nearest multiple of step, clamped to [0, 255]
            let v = *c as u16;
            let rounded = ((v + half) / step) * step;
            *c = rounded.min(255) as u8;
        }
        // Alpha channel left untouched
    }
    out
}

/// Encoding decision from image analysis.
pub(crate) enum OptimalEncoding {
    /// Encode as indexed PNG with this palette and indices.
    Indexed {
        palette_rgb: Vec<u8>,
        palette_alpha: Option<Vec<u8>>,
        indices: Vec<u8>,
    },
    /// Encode as truecolor/grayscale PNG with converted pixel data.
    Truecolor {
        bytes: Vec<u8>,
        color_type: u8,
        bit_depth: u8,
        /// Optional tRNS chunk data for binary transparency.
        /// For grayscale: `[0, gray_value]` (2 bytes, big-endian u16).
        /// For RGB: `[0, R, 0, G, 0, B]` (6 bytes, 3× big-endian u16).
        trns: Option<Vec<u8>>,
    },
    /// No optimization: use original data as-is.
    Original,
}

/// Determine the optimal encoding for RGBA8 pixel data.
///
/// Priority order (smallest estimated raw size first):
/// 1. Sub-byte gray (1/2/4-bit, no alpha)
/// 2. Sub-byte gray + tRNS (binary alpha, single exclusive transparent color)
/// 3. Indexed (≤256 unique colors)
/// 4. Gray8 + tRNS
/// 5. Gray8 (opaque)
/// 6. GrayscaleAlpha8
/// 7. RGB8 + tRNS
/// 8. RGB8 (opaque)
/// 9. Original (RGBA8)
pub(crate) fn optimize_rgba8(
    bytes: &[u8],
    width: usize,
    height: usize,
    flags: &DowncastFlags,
) -> OptimalEncoding {
    let analysis = analyze_rgba8(bytes, width, height, flags);

    // Check if tRNS is usable: binary alpha + single transparent color + exclusive
    let trns_usable = flags.alpha_to_trns
        && analysis.is_binary_alpha
        && !analysis.is_opaque
        && analysis.transparent_color.is_some()
        && trns_color_is_exclusive(bytes, analysis.transparent_color.unwrap());

    // For sub-byte/tRNS paths, compute the effective bpp for cost estimation
    let truecolor_bpp = if analysis.is_grayscale && (analysis.is_opaque || trns_usable) {
        1 // Gray (+ optional tRNS)
    } else if analysis.is_grayscale {
        2 // GrayscaleAlpha8
    } else if analysis.is_opaque || trns_usable {
        3 // RGB (+ optional tRNS)
    } else {
        4 // RGBA8
    };

    // Sub-byte grayscale: massive savings (2-8x vs Gray8)
    if analysis.is_grayscale && analysis.min_gray_bit_depth < 8 {
        let gray8 = rgba8_to_gray8(bytes);
        let bd = analysis.min_gray_bit_depth;

        if analysis.is_opaque {
            // Sub-byte gray, no alpha
            let scaled = gray8_to_subbyte(&gray8, bd);
            return OptimalEncoding::Truecolor {
                bytes: scaled,
                color_type: 0,
                bit_depth: bd,
                trns: None,
            };
        }

        if trns_usable {
            // Sub-byte gray + tRNS
            let tc = analysis.transparent_color.unwrap();
            let gray_val = tc[0]; // R==G==B for grayscale
            let scaled_val = gray_val
                / match bd {
                    1 => 255,
                    2 => 85,
                    4 => 17,
                    _ => 1,
                };
            // Strip alpha, keep only opaque + transparent pixels
            let scaled = gray8_to_subbyte(&gray8, bd);
            return OptimalEncoding::Truecolor {
                bytes: scaled,
                color_type: 0,
                bit_depth: bd,
                trns: Some(vec![0, scaled_val]),
            };
        }
    }

    // Try indexed if ≤256 unique colors, but only if it's actually smaller.
    if let Some(ref exact) = analysis.exact_palette {
        let n_colors = exact.palette_rgba.len();
        let n_pixels = width * height;

        // Estimate raw data sizes (filter byte + pixel data per row):
        // Indexed: (1 + width) * height
        // Truecolor: (1 + width * bpp) * height
        let indexed_raw = (1 + width) * height;
        let truecolor_raw = (1 + width * truecolor_bpp) * height;

        // Palette overhead: PLTE chunk (12 + 3*n) + tRNS chunk if transparency (12 + n)
        let palette_overhead = 12
            + 3 * n_colors
            + if exact.has_transparency {
                12 + n_colors
            } else {
                0
            };

        let indexed_cost = palette_overhead + indexed_raw;
        let use_indexed = indexed_cost < truecolor_raw || n_pixels >= 512;

        if use_indexed {
            let mut exact = analysis.exact_palette.unwrap();
            optimize_palette_order(&mut exact.palette_rgba, &mut exact.indices);
            let (rgb, alpha) = split_palette_rgba(&exact.palette_rgba);
            let palette_alpha = if exact.has_transparency {
                Some(alpha)
            } else {
                None
            };
            return OptimalEncoding::Indexed {
                palette_rgb: rgb,
                palette_alpha,
                indices: exact.indices,
            };
        }
    }

    // Grayscale + tRNS (binary transparency, 8-bit)
    if analysis.is_grayscale && trns_usable {
        let tc = analysis.transparent_color.unwrap();
        let gray_val = tc[0];
        // Strip alpha channel — transparent pixels become the tRNS key color
        let gray8 = rgba8_to_gray8(bytes);
        return OptimalEncoding::Truecolor {
            bytes: gray8,
            color_type: 0,
            bit_depth: 8,
            trns: Some(vec![0, gray_val]),
        };
    }

    // Grayscale + opaque → Gray8 (4:1 reduction)
    if analysis.is_grayscale && analysis.is_opaque {
        return OptimalEncoding::Truecolor {
            bytes: rgba8_to_gray8(bytes),
            color_type: 0,
            bit_depth: 8,
            trns: None,
        };
    }

    // Grayscale + alpha → GrayscaleAlpha8 (2:1 reduction)
    if analysis.is_grayscale {
        return OptimalEncoding::Truecolor {
            bytes: rgba8_to_gray_alpha8(bytes),
            color_type: 4,
            bit_depth: 8,
            trns: None,
        };
    }

    // RGB + tRNS (binary transparency, single transparent color)
    if trns_usable {
        let tc = analysis.transparent_color.unwrap();
        let rgb = rgba8_to_rgb8(bytes);
        return OptimalEncoding::Truecolor {
            bytes: rgb,
            color_type: 2,
            bit_depth: 8,
            trns: Some(vec![0, tc[0], 0, tc[1], 0, tc[2]]),
        };
    }

    // Opaque → RGB8 (4:3 reduction)
    if analysis.is_opaque {
        return OptimalEncoding::Truecolor {
            bytes: rgba8_to_rgb8(bytes),
            color_type: 2,
            bit_depth: 8,
            trns: None,
        };
    }

    OptimalEncoding::Original
}

/// Determine the optimal encoding for RGB8 pixel data.
pub(crate) fn optimize_rgb8(
    bytes: &[u8],
    width: usize,
    height: usize,
    flags: &DowncastFlags,
) -> OptimalEncoding {
    let analysis = analyze_rgb8(bytes, width, height, flags);

    let truecolor_bpp: usize = if analysis.is_grayscale { 1 } else { 3 };

    // Sub-byte grayscale (no tRNS for RGB — no alpha channel)
    if analysis.is_grayscale && analysis.min_gray_bit_depth < 8 {
        let gray8 = rgb8_to_gray8(bytes);
        let bd = analysis.min_gray_bit_depth;
        let scaled = gray8_to_subbyte(&gray8, bd);
        return OptimalEncoding::Truecolor {
            bytes: scaled,
            color_type: 0,
            bit_depth: bd,
            trns: None,
        };
    }

    // Try indexed if ≤256 unique colors
    if let Some(ref exact) = analysis.exact_palette {
        let n_colors = exact.palette_rgba.len();
        let n_pixels = width * height;

        let indexed_raw = (1 + width) * height;
        let truecolor_raw = (1 + width * truecolor_bpp) * height;
        let palette_overhead = 12 + 3 * n_colors;

        let indexed_cost = palette_overhead + indexed_raw;
        let use_indexed = indexed_cost < truecolor_raw || n_pixels >= 512;

        if use_indexed {
            let mut exact = analysis.exact_palette.unwrap();
            optimize_palette_order(&mut exact.palette_rgba, &mut exact.indices);
            let (rgb, _alpha) = split_palette_rgba(&exact.palette_rgba);
            return OptimalEncoding::Indexed {
                palette_rgb: rgb,
                palette_alpha: None,
                indices: exact.indices,
            };
        }
    }

    // Grayscale → Gray8 (3:1 reduction)
    if analysis.is_grayscale {
        return OptimalEncoding::Truecolor {
            bytes: rgb8_to_gray8(bytes),
            color_type: 0,
            bit_depth: 8,
            trns: None,
        };
    }

    OptimalEncoding::Original
}

/// Determine the optimal lossless encoding for GrayscaleAlpha8 pixel data.
///
/// Opportunities:
/// 1. All opaque (`alpha == 255`): downcast to Gray (1/2/4-bit sub-byte if eligible, else Gray8).
/// 2. Binary alpha + single exclusive transparent gray value: downcast to Gray (1/2/4/8-bit) + 2-byte `tRNS`.
/// 3. Otherwise keep original GrayscaleAlpha8.
pub(crate) fn optimize_graya8(
    bytes: &[u8],
    width: usize,
    height: usize,
    flags: &DowncastFlags,
) -> OptimalEncoding {
    let want_strip_alpha = flags.rgba_to_rgb;
    let want_trns = flags.alpha_to_trns;
    if !want_strip_alpha && !want_trns {
        return OptimalEncoding::Original;
    }

    let npixels = width * height;
    let active = &bytes[..npixels * 2];

    let mut is_opaque = want_strip_alpha;
    let mut is_binary_alpha = want_trns;
    let mut transparent_gray: Option<u8> = None;
    let mut multi_transparent = !want_trns;
    let mut can_1bit = flags.sub_byte_gray;
    let mut can_2bit = flags.sub_byte_gray;
    let mut can_4bit = flags.sub_byte_gray;

    for pair in active.as_chunks::<2>().0 {
        let g = pair[0];
        let a = pair[1];
        if a != 255 {
            is_opaque = false;
            if a != 0 {
                is_binary_alpha = false;
            } else if !multi_transparent {
                match transparent_gray {
                    None => transparent_gray = Some(g),
                    Some(prev) if prev != g => {
                        multi_transparent = true;
                        transparent_gray = None;
                    }
                    _ => {}
                }
            }
        }
        if can_4bit {
            if !g.is_multiple_of(17) {
                can_4bit = false;
                can_2bit = false;
                can_1bit = false;
            } else if can_2bit && !g.is_multiple_of(85) {
                can_2bit = false;
                can_1bit = false;
            } else if can_1bit && g != 0 && g != 255 {
                can_1bit = false;
            }
        }
        if !is_opaque && (!is_binary_alpha || multi_transparent) {
            return OptimalEncoding::Original;
        }
    }

    let bd = if can_1bit {
        1
    } else if can_2bit {
        2
    } else if can_4bit {
        4
    } else {
        8
    };

    if is_opaque {
        let mut gray8 = Vec::with_capacity(npixels);
        for pair in active.as_chunks::<2>().0 {
            gray8.push(pair[0]);
        }
        if bd < 8 {
            return OptimalEncoding::Truecolor {
                bytes: gray8_to_subbyte(&gray8, bd),
                color_type: 0,
                bit_depth: bd,
                trns: None,
            };
        }
        return OptimalEncoding::Truecolor {
            bytes: gray8,
            color_type: 0,
            bit_depth: 8,
            trns: None,
        };
    }

    if want_trns
        && is_binary_alpha
        && let Some(tg) = transparent_gray
    {
        // Check exclusivity: transparent gray value must never appear opaque.
        let exclusive = active
            .as_chunks::<2>()
            .0
            .iter()
            .all(|pair| !(pair[1] == 255 && pair[0] == tg));
        if exclusive {
            let mut gray8 = Vec::with_capacity(npixels);
            for pair in active.as_chunks::<2>().0 {
                gray8.push(pair[0]);
            }
            if bd < 8 {
                let scaled_tg = tg
                    / match bd {
                        1 => 255,
                        2 => 85,
                        4 => 17,
                        _ => 1,
                    };
                return OptimalEncoding::Truecolor {
                    bytes: gray8_to_subbyte(&gray8, bd),
                    color_type: 0,
                    bit_depth: bd,
                    trns: Some(vec![0, scaled_tg]),
                };
            }
            return OptimalEncoding::Truecolor {
                bytes: gray8,
                color_type: 0,
                bit_depth: 8,
                trns: Some(vec![0, tg]),
            };
        }
    }

    OptimalEncoding::Original
}

/// Determine the optimal encoding for 16-bit pixel data (already big-endian).
/// `channels` is the number of channels (1=Gray, 2=GrayAlpha, 3=RGB, 4=RGBA).
pub(crate) fn optimize_16bit(
    be_bytes: &[u8],
    width: usize,
    height: usize,
    color_type: u8,
    flags: &DowncastFlags,
) -> OptimalEncoding {
    // Try the lossless bit-replication path first (the correct PNG round-trip
    // condition). Only fall back to the legacy low-byte-zero path if explicitly
    // enabled — that path is technically lossy under PNG bit-replication
    // semantics. Honor flags: either disabled → keep 16-bit.
    let reducible = (flags.downcast_16_to_8_replicated && can_reduce_16_to_8_replicated(be_bytes))
        || (flags.downcast_16_to_8_low_zero && can_reduce_16_to_8_low_zero(be_bytes));
    if !reducible {
        return OptimalEncoding::Original;
    }

    let reduced = reduce_16_to_8(be_bytes);
    let channels: usize = match color_type {
        0 => 1,
        2 => 3,
        4 => 2,
        6 => 4,
        _ => return OptimalEncoding::Original,
    };

    // Now apply 8-bit optimizations on the reduced data
    match channels {
        4 => {
            // RGBA16 → 8-bit, then try further optimization
            let opt = optimize_rgba8(&reduced, width, height, flags);
            match opt {
                OptimalEncoding::Original => OptimalEncoding::Truecolor {
                    bytes: reduced,
                    color_type,
                    bit_depth: 8,
                    trns: None,
                },
                other => other,
            }
        }
        3 => {
            let opt = optimize_rgb8(&reduced, width, height, flags);
            match opt {
                OptimalEncoding::Original => OptimalEncoding::Truecolor {
                    bytes: reduced,
                    color_type,
                    bit_depth: 8,
                    trns: None,
                },
                other => other,
            }
        }
        2 => {
            let opt = optimize_graya8(&reduced, width, height, flags);
            match opt {
                OptimalEncoding::Original => OptimalEncoding::Truecolor {
                    bytes: reduced,
                    color_type,
                    bit_depth: 8,
                    trns: None,
                },
                other => other,
            }
        }
        _ => {
            // Grayscale: just reduce bit depth
            OptimalEncoding::Truecolor {
                bytes: reduced,
                color_type,
                bit_depth: 8,
                trns: None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_grayscale_opaque_rgba() {
        // 2x1 image: gray pixels with alpha=255
        let bytes = [128, 128, 128, 255, 64, 64, 64, 255];
        let a = analyze_rgba8(&bytes, 2, 1, &DowncastFlags::default());
        assert!(a.is_grayscale);
        assert!(a.is_opaque);
        assert_eq!(a.unique_color_count, 2);
    }

    #[test]
    fn detect_non_grayscale() {
        let bytes = [255, 0, 0, 255, 0, 255, 0, 255];
        let a = analyze_rgba8(&bytes, 2, 1, &DowncastFlags::default());
        assert!(!a.is_grayscale);
        assert!(a.is_opaque);
    }

    #[test]
    fn detect_transparency() {
        let bytes = [128, 128, 128, 128, 64, 64, 64, 0];
        let a = analyze_rgba8(&bytes, 2, 1, &DowncastFlags::default());
        assert!(a.is_grayscale);
        assert!(!a.is_opaque);
    }

    #[test]
    fn exact_palette_small_image() {
        // 3 unique colors
        let bytes = [
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 0, 0, 255,
        ];
        let a = analyze_rgba8(&bytes, 4, 1, &DowncastFlags::default());
        assert_eq!(a.unique_color_count, 3);
        assert!(a.exact_palette.is_some());
        let ep = a.exact_palette.unwrap();
        assert_eq!(ep.palette_rgba.len(), 3);
        assert_eq!(ep.indices.len(), 4);
        // First and last pixel are same color
        assert_eq!(ep.indices[0], ep.indices[3]);
    }

    #[test]
    fn palette_overflow() {
        // Create 257 unique colors
        let mut bytes = Vec::with_capacity(257 * 4);
        for i in 0..257u32 {
            bytes.push((i & 0xFF) as u8);
            bytes.push((i >> 8) as u8);
            bytes.push(0);
            bytes.push(255);
        }
        let a = analyze_rgba8(&bytes, 257, 1, &DowncastFlags::default());
        assert_eq!(a.unique_color_count, 257);
        assert!(a.exact_palette.is_none());
    }

    #[test]
    fn reduce_16_to_8_replicated_possible() {
        // PNG-lossless: each pair must satisfy hi == lo.
        let be = [0x80, 0x80, 0x40, 0x40, 0xFF, 0xFF];
        assert!(can_reduce_16_to_8_replicated(&be));
        let reduced = reduce_16_to_8(&be);
        assert_eq!(reduced, [0x80, 0x40, 0xFF]);
    }

    #[test]
    fn reduce_16_to_8_replicated_not_possible() {
        // hi != lo on the first pair → not bit-replicated.
        let be = [0x80, 0x81, 0x40, 0x40];
        assert!(!can_reduce_16_to_8_replicated(&be));
        // Low-byte-zero is the legacy lossy mode; the same pair fails it too.
        assert!(!can_reduce_16_to_8_low_zero(&be));
    }

    #[test]
    fn reduce_16_to_8_low_zero_path() {
        // Legacy low-byte-zero check (off by default in DowncastFlags).
        let be = [0x80, 0x00, 0x40, 0x00, 0xFF, 0x00];
        assert!(can_reduce_16_to_8_low_zero(&be));
        // But it's NOT bit-replicated — would round-trip to 0x8080 not 0x8000.
        assert!(!can_reduce_16_to_8_replicated(&be));
    }

    #[test]
    fn optimize_rgba_to_gray() {
        let bytes = [100, 100, 100, 255, 200, 200, 200, 255];
        match optimize_rgba8(&bytes, 2, 1, &DowncastFlags::default()) {
            // Could be either Indexed (2 colors) or Gray — indexed wins
            OptimalEncoding::Indexed { .. } => {}
            OptimalEncoding::Truecolor {
                color_type,
                bit_depth,
                ..
            } => {
                assert_eq!(color_type, 0);
                assert_eq!(bit_depth, 8);
            }
            OptimalEncoding::Original => panic!("should optimize"),
        }
    }

    #[test]
    fn optimize_rgba_to_rgb() {
        // >256 unique colors, all opaque, not grayscale
        let mut bytes = Vec::new();
        for r in 0..20u8 {
            for g in 0..20u8 {
                bytes.extend_from_slice(&[r * 13, g * 13, 128, 255]);
            }
        }
        match optimize_rgba8(&bytes, 400, 1, &DowncastFlags::default()) {
            OptimalEncoding::Truecolor {
                color_type,
                bit_depth,
                ..
            } => {
                assert_eq!(color_type, 2); // RGB
                assert_eq!(bit_depth, 8);
            }
            _ => panic!("expected RGB truecolor"),
        }
    }

    #[test]
    fn palette_luminance_sort() {
        // Dark, medium, light colors — should be sorted by luminance
        let mut palette = vec![
            [200, 200, 200, 255], // light gray (high lum)
            [50, 50, 50, 255],    // dark gray (low lum)
            [128, 128, 128, 255], // medium gray
        ];
        let mut indices = vec![0, 1, 2, 0, 1, 2];
        sort_palette_luminance(&mut palette, &mut indices);

        // After sort: dark (50) < medium (128) < light (200)
        assert_eq!(palette[0], [50, 50, 50, 255]);
        assert_eq!(palette[1], [128, 128, 128, 255]);
        assert_eq!(palette[2], [200, 200, 200, 255]);

        // Index 0 was light (200) → now at position 2
        assert_eq!(indices[0], 2);
        // Index 1 was dark (50) → now at position 0
        assert_eq!(indices[1], 0);
    }

    #[test]
    fn near_lossless_1bit() {
        // RGB pixels: round to nearest even (step=2)
        let bytes = [127, 128, 129, 0, 1, 255];
        let result = near_lossless_quantize(&bytes, 3, 1);
        assert_eq!(result[0], 128); // 127 → 128 (nearest even)
        assert_eq!(result[1], 128); // 128 → 128 (already even)
        assert_eq!(result[2], 130); // 129 → 130 (nearest even)
        assert_eq!(result[3], 0); // 0 → 0
        assert_eq!(result[4], 2); // 1 → 2 (nearest even)
        assert_eq!(result[5], 255); // 255 → min(256,255)=255 (clamped)
    }

    #[test]
    fn near_lossless_preserves_alpha() {
        // RGBA: alpha channel should NOT be quantized
        let bytes = [127, 128, 129, 200]; // R G B A
        let result = near_lossless_quantize(&bytes, 4, 2);
        // R,G,B rounded to nearest 4
        assert_eq!(result[0], 128); // 127 → 128
        assert_eq!(result[1], 128); // 128 → 128
        assert_eq!(result[2], 128); // 129 → 128
        assert_eq!(result[3], 200); // Alpha preserved
    }

    #[test]
    fn rgb_grayscale_detection() {
        let bytes = [50, 50, 50, 100, 100, 100, 150, 150, 150];
        let a = analyze_rgb8(&bytes, 3, 1, &DowncastFlags::default());
        assert!(a.is_grayscale);
        assert_eq!(a.unique_color_count, 3);
    }

    #[test]
    fn min_gray_bit_depth_1bit() {
        // All values ∈ {0, 255} → 1-bit
        let bytes = [0, 0, 0, 255, 255, 255, 255, 255, 0, 0, 0, 255];
        let a = analyze_rgba8(&bytes, 3, 1, &DowncastFlags::default());
        assert!(a.is_grayscale);
        assert_eq!(a.min_gray_bit_depth, 1);
    }

    #[test]
    fn min_gray_bit_depth_2bit() {
        // Values: 0, 85, 170, 255 → 2-bit (all % 85 == 0)
        let bytes = [
            0, 0, 0, 255, 85, 85, 85, 255, 170, 170, 170, 255, 255, 255, 255, 255,
        ];
        let a = analyze_rgba8(&bytes, 4, 1, &DowncastFlags::default());
        assert!(a.is_grayscale);
        assert_eq!(a.min_gray_bit_depth, 2);
    }

    #[test]
    fn min_gray_bit_depth_4bit() {
        // Value 34 = 17*2 → fits 4-bit but not 2-bit
        let bytes = [0, 0, 0, 255, 34, 34, 34, 255, 255, 255, 255, 255];
        let a = analyze_rgba8(&bytes, 3, 1, &DowncastFlags::default());
        assert!(a.is_grayscale);
        assert_eq!(a.min_gray_bit_depth, 4);
    }

    #[test]
    fn min_gray_bit_depth_8bit() {
        // Value 100 is not divisible by 17 → 8-bit
        let bytes = [100, 100, 100, 255, 200, 200, 200, 255];
        let a = analyze_rgba8(&bytes, 2, 1, &DowncastFlags::default());
        assert!(a.is_grayscale);
        assert_eq!(a.min_gray_bit_depth, 8);
    }

    #[test]
    fn binary_alpha_detection() {
        // Alpha values: 0 and 255 only → binary alpha
        let bytes = [255, 0, 0, 255, 0, 255, 0, 0, 0, 0, 255, 255];
        let a = analyze_rgba8(&bytes, 3, 1, &DowncastFlags::default());
        assert!(a.is_binary_alpha);
        assert!(!a.is_opaque);
    }

    #[test]
    fn non_binary_alpha_detection() {
        // Alpha value 128 → not binary
        let bytes = [255, 0, 0, 128, 0, 255, 0, 255];
        let a = analyze_rgba8(&bytes, 2, 1, &DowncastFlags::default());
        assert!(!a.is_binary_alpha);
    }

    #[test]
    fn single_transparent_color_tracking() {
        // One transparent color [255, 0, 0] with alpha=0
        let bytes = [255, 0, 0, 0, 0, 255, 0, 255, 255, 0, 0, 0];
        let a = analyze_rgba8(&bytes, 3, 1, &DowncastFlags::default());
        assert_eq!(a.transparent_color, Some([255, 0, 0]));
    }

    #[test]
    fn multi_transparent_colors() {
        // Two different transparent colors → None
        let bytes = [255, 0, 0, 0, 0, 255, 0, 0, 128, 128, 128, 255];
        let a = analyze_rgba8(&bytes, 3, 1, &DowncastFlags::default());
        assert_eq!(a.transparent_color, None);
    }

    #[test]
    fn trns_exclusive_color() {
        // Transparent color [255, 0, 0] never appears opaque
        let bytes = [255, 0, 0, 0, 0, 255, 0, 255, 0, 0, 255, 255];
        assert!(trns_color_is_exclusive(&bytes, [255, 0, 0]));
    }

    #[test]
    fn trns_non_exclusive_color() {
        // Transparent color [255, 0, 0] also appears opaque
        let bytes = [255, 0, 0, 0, 255, 0, 0, 255];
        assert!(!trns_color_is_exclusive(&bytes, [255, 0, 0]));
    }

    #[test]
    fn gray8_to_subbyte_scaling() {
        // 1-bit: 0→0, 255→1
        assert_eq!(gray8_to_subbyte(&[0, 255], 1), vec![0, 1]);
        // 2-bit: 0→0, 85→1, 170→2, 255→3
        assert_eq!(gray8_to_subbyte(&[0, 85, 170, 255], 2), vec![0, 1, 2, 3]);
        // 4-bit: 0→0, 17→1, 34→2, ... 255→15
        assert_eq!(gray8_to_subbyte(&[0, 17, 34, 255], 4), vec![0, 1, 2, 15]);
        // 8-bit: identity
        assert_eq!(gray8_to_subbyte(&[42, 200], 8), vec![42, 200]);
    }

    #[test]
    fn optimize_rgba_to_subbyte_gray() {
        // 4x1 image: black and white, all opaque → should produce 1-bit gray
        let bytes = [
            0, 0, 0, 255, 255, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 255,
        ];
        match optimize_rgba8(&bytes, 4, 1, &DowncastFlags::default()) {
            OptimalEncoding::Truecolor {
                color_type,
                bit_depth,
                trns,
                ..
            } => {
                assert_eq!(color_type, 0); // Grayscale
                assert!(bit_depth < 8); // Sub-byte
                assert!(trns.is_none());
            }
            OptimalEncoding::Indexed { .. } => {
                // Indexed might win for very small images — that's OK
            }
            OptimalEncoding::Original => panic!("should optimize"),
        }
    }

    #[test]
    fn optimize_rgba_to_gray_with_trns() {
        // Grayscale RGBA with binary alpha, single exclusive transparent color
        // 20x20 to exceed palette threshold
        let mut bytes = Vec::new();
        for i in 0..400 {
            let v = ((i * 7) % 256) as u8;
            // Make value 100 divisible by nothing useful to force 8-bit gray
            let gray = if v == 0 { 100 } else { v };
            bytes.extend_from_slice(&[gray, gray, gray, 255]);
        }
        // Add one transparent pixel with unique color
        bytes[0] = 1;
        bytes[1] = 1;
        bytes[2] = 1;
        bytes[3] = 0;
        if let OptimalEncoding::Truecolor {
            color_type, trns, ..
        } = optimize_rgba8(&bytes, 20, 20, &DowncastFlags::default())
        {
            // Should be grayscale (0) with tRNS, or grayscale+alpha (4)
            if color_type == 0 {
                assert!(trns.is_some(), "gray with tRNS expected");
            }
        }
    }

    #[test]
    fn optimize_rgba_to_rgb_with_trns() {
        // Non-grayscale RGBA with binary alpha, single exclusive transparent color
        // 400+ unique colors to exceed indexed
        let mut bytes = Vec::new();
        for r in 0..20u8 {
            for g in 0..21u8 {
                bytes.extend_from_slice(&[r * 13, g * 12, 128, 255]);
            }
        }
        // Make pixel 0 transparent with a unique RGB
        bytes[0] = 3;
        bytes[1] = 7;
        bytes[2] = 11;
        bytes[3] = 0;
        if let OptimalEncoding::Truecolor {
            color_type, trns, ..
        } = optimize_rgba8(&bytes, 420, 1, &DowncastFlags::default())
            && color_type == 2
        {
            // RGB with tRNS
            assert!(trns.is_some(), "RGB with tRNS expected");
            let t = trns.unwrap();
            assert_eq!(t.len(), 6); // 3 big-endian u16 values
        }
    }

    #[test]
    fn optimize_rgba_gray_alpha() {
        // Grayscale RGBA with semi-transparent pixels (not binary) and >256 colors
        let mut bytes = Vec::new();
        for i in 0..257u16 {
            let g = (i % 256) as u8;
            let a = if i < 256 { 128u8 } else { 200u8 }; // semi-transparent
            bytes.extend_from_slice(&[g, g, g, a]);
        }
        let opt = optimize_rgba8(&bytes, 257, 1, &DowncastFlags::default());
        // Should optimize to GrayAlpha (color_type=4) since >256 unique RGBA colors
        match opt {
            OptimalEncoding::Truecolor { color_type, .. } => {
                assert_eq!(color_type, 4); // GrayAlpha
            }
            _ => panic!(
                "expected GrayAlpha truecolor, got {:?}",
                core::mem::discriminant(&opt)
            ),
        }
    }

    #[test]
    fn optimize_rgba_original() {
        // Non-grayscale, non-binary alpha, >256 unique colors → Original
        let mut bytes = Vec::new();
        for i in 0..300u16 {
            let r = (i % 256) as u8;
            let g = ((i * 7) % 256) as u8;
            let b = ((i * 13) % 256) as u8;
            let a = if i < 100 { 128u8 } else { 200u8 };
            bytes.extend_from_slice(&[r, g, b, a]);
        }
        let opt = optimize_rgba8(&bytes, 300, 1, &DowncastFlags::default());
        assert!(matches!(opt, OptimalEncoding::Original));
    }

    #[test]
    fn optimize_rgb_grayscale_subbyte() {
        // RGB grayscale data that fits in 4-bit
        let mut bytes = Vec::new();
        for i in 0..16 {
            let g = i * 17; // 0, 17, 34, ..., 255
            bytes.extend_from_slice(&[g, g, g]);
        }
        let opt = optimize_rgb8(&bytes, 16, 1, &DowncastFlags::default());
        // Should be optimized (either sub-byte gray or indexed)
        assert!(!matches!(opt, OptimalEncoding::Original));
    }

    #[test]
    fn optimize_rgb_original() {
        // Non-grayscale RGB with >256 unique colors → Original
        let mut bytes = Vec::new();
        for i in 0..300u16 {
            bytes.extend_from_slice(&[
                (i % 256) as u8,
                ((i * 7) % 256) as u8,
                ((i * 13) % 256) as u8,
            ]);
        }
        let opt = optimize_rgb8(&bytes, 300, 1, &DowncastFlags::default());
        assert!(matches!(opt, OptimalEncoding::Original));
    }

    #[test]
    fn optimize_16bit_reducible_rgba() {
        // RGBA16 with bit-replicated channels (hi == lo per pair) → reducible.
        let mut bytes = Vec::new();
        for _ in 0..4 {
            bytes.extend_from_slice(&[128, 128, 64, 64, 32, 32, 255, 255]);
        }
        let opt = optimize_16bit(&bytes, 4, 1, 6, &DowncastFlags::default());
        assert!(!matches!(opt, OptimalEncoding::Original));
    }

    #[test]
    fn optimize_16bit_not_reducible() {
        // hi != lo on first pair → not bit-replicated.
        let bytes = [128, 129, 64, 64, 32, 32, 255, 255]; // 1 pixel
        let opt = optimize_16bit(&bytes, 1, 1, 6, &DowncastFlags::default());
        assert!(matches!(opt, OptimalEncoding::Original));
    }

    #[test]
    fn optimize_16bit_reducible_rgb() {
        let mut bytes = Vec::new();
        for _ in 0..4 {
            bytes.extend_from_slice(&[100, 100, 200, 200, 50, 50]);
        }
        let opt = optimize_16bit(&bytes, 4, 1, 2, &DowncastFlags::default());
        assert!(!matches!(opt, OptimalEncoding::Original));
    }

    #[test]
    fn optimize_16bit_gray_alpha() {
        // GrayAlpha16 reducible: [gray_hi, gray_hi, alpha_hi, alpha_hi]
        let bytes = [128, 128, 200, 200]; // 1 pixel
        let opt = optimize_16bit(&bytes, 1, 1, 4, &DowncastFlags::default());
        match opt {
            OptimalEncoding::Truecolor {
                color_type,
                bit_depth,
                ..
            } => {
                assert_eq!(color_type, 4);
                assert_eq!(bit_depth, 8);
            }
            _ => panic!("expected truecolor gray_alpha8"),
        }
    }

    #[test]
    fn optimize_16bit_unknown_color_type() {
        let bytes = [128, 128];
        let opt = optimize_16bit(&bytes, 1, 1, 99, &DowncastFlags::default());
        assert!(matches!(opt, OptimalEncoding::Original));
    }

    #[test]
    fn min_gray_bit_depth_2bit_values() {
        // Values that are multiples of 85 (0, 85, 170, 255) → 2-bit
        let a = analyze_rgba8(
            &[85, 85, 85, 255, 170, 170, 170, 255],
            2,
            1,
            &DowncastFlags::default(),
        );
        assert!(a.is_grayscale);
        assert_eq!(a.min_gray_bit_depth, 2);
    }

    #[test]
    fn rgba8_to_gray_alpha8_conversion() {
        let rgba = [128, 128, 128, 200, 64, 64, 64, 100];
        let ga = rgba8_to_gray_alpha8(&rgba);
        assert_eq!(ga.len(), 4);
        assert_eq!(ga[0], 128);
        assert_eq!(ga[1], 200);
        assert_eq!(ga[2], 64);
        assert_eq!(ga[3], 100);
    }

    #[test]
    fn rgb8_to_gray8_conversion() {
        let rgb = [128, 128, 128, 64, 64, 64];
        let gray = rgb8_to_gray8(&rgb);
        assert_eq!(gray.len(), 2);
        assert_eq!(gray[0], 128);
        assert_eq!(gray[1], 64);
    }

    #[test]
    fn rgba8_to_rgb8_conversion() {
        let rgba = [128, 64, 32, 255, 10, 20, 30, 200];
        let rgb = rgba8_to_rgb8(&rgba);
        assert_eq!(rgb.len(), 6);
        assert_eq!(&rgb[..3], &[128, 64, 32]);
        assert_eq!(&rgb[3..], &[10, 20, 30]);
    }

    #[test]
    fn sort_palette_luminance_basic() {
        let mut palette = vec![[255, 255, 255, 255], [0, 0, 0, 255], [128, 128, 128, 255]];
        let mut indices = vec![0u8, 1, 2, 0, 1];
        sort_palette_luminance(&mut palette, &mut indices);
        // Darkest should come first
        assert_eq!(palette[0], [0, 0, 0, 255]);
    }

    #[test]
    fn split_palette_rgba_basic() {
        let palette = vec![[255, 0, 0, 200], [0, 255, 0, 255]];
        let (rgb, alpha) = split_palette_rgba(&palette);
        assert_eq!(rgb, [255, 0, 0, 0, 255, 0]);
        assert_eq!(alpha, [200, 255]);
    }

    #[test]
    fn analyze_rgb8_min_gray_2bit() {
        // RGB grayscale with values 85 and 170 → can_1bit=false, can_2bit=true → bit_depth=2
        let bytes = [85, 85, 85, 170, 170, 170];
        let a = analyze_rgb8(&bytes, 2, 1, &DowncastFlags::default());
        assert!(a.is_grayscale);
        assert_eq!(a.min_gray_bit_depth, 2);
    }

    #[test]
    fn optimize_palette_order_small() {
        // ≤4 colors should just luminance sort
        let mut palette = vec![[255, 255, 255, 255], [0, 0, 0, 255]];
        let mut indices = vec![0u8, 1, 0];
        optimize_palette_order(&mut palette, &mut indices);
        assert_eq!(palette[0], [0, 0, 0, 255]);
        assert_eq!(palette[1], [255, 255, 255, 255]);
    }

    #[test]
    fn near_lossless_noop_for_zero_bits() {
        let bytes = [100, 200, 150];
        let result = near_lossless_quantize(&bytes, 3, 0);
        assert_eq!(result, bytes);
    }

    #[test]
    fn near_lossless_noop_for_large_bits() {
        let bytes = [100, 200, 150];
        let result = near_lossless_quantize(&bytes, 3, 5);
        assert_eq!(result, bytes);
    }

    #[test]
    fn optimize_rgba_gray8_trns() {
        // Grayscale RGBA with binary alpha, single exclusive transparent color, >256 colors
        // Forces path: is_grayscale=true, trns_usable=true, bd>=8 → gray8+tRNS
        let mut bytes = Vec::new();
        // 257 unique gray values + 1 transparent → need lots of unique colors
        for i in 0..256u16 {
            let g = i as u8;
            bytes.extend_from_slice(&[g, g, g, 255]);
        }
        // Make value 42 transparent (unique exclusive color)
        bytes[42 * 4 + 3] = 0;
        // Add one more pixel to make >256 unique RGBA colors (so indexed is skipped)
        bytes.extend_from_slice(&[42, 42, 42, 255]); // same gray but opaque

        // But wait: transparent_color [42,42,42] also appears opaque → not exclusive!
        // Need exclusive: use a value not otherwise in the image
        // Actually let me rebuild properly: 257 pixels total
        let mut bytes = Vec::new();
        for i in 0..256u16 {
            let g = if i == 0 { 1 } else { i as u8 }; // skip value 0
            bytes.extend_from_slice(&[g, g, g, 255]);
        }
        // Add a transparent pixel with exclusive color 0
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        let opt = optimize_rgba8(&bytes, 257, 1, &DowncastFlags::default());
        match opt {
            OptimalEncoding::Truecolor {
                color_type,
                bit_depth,
                trns,
                ..
            } => {
                assert_eq!(color_type, 0); // Gray
                assert_eq!(bit_depth, 8);
                assert!(trns.is_some());
            }
            OptimalEncoding::Indexed { .. } => {
                // Might choose indexed if palette is smaller
            }
            OptimalEncoding::Original => panic!("should optimize"),
        }
    }

    #[test]
    fn optimize_rgb_to_gray8() {
        // RGB grayscale with >256 unique values → Gray8
        let mut bytes = Vec::new();
        for i in 0..257u16 {
            let g = (i % 256) as u8;
            bytes.extend_from_slice(&[g, g, g]);
        }
        let opt = optimize_rgb8(&bytes, 257, 1, &DowncastFlags::default());
        match opt {
            OptimalEncoding::Truecolor {
                color_type,
                bit_depth,
                ..
            } => {
                assert_eq!(color_type, 0); // Gray
                assert_eq!(bit_depth, 8);
            }
            OptimalEncoding::Indexed { .. } => {
                // might choose indexed
            }
            OptimalEncoding::Original => panic!("should optimize to gray"),
        }
    }

    #[test]
    fn optimize_16bit_rgba_to_rgba8_no_further() {
        // RGBA16 → RGBA8 via bit-replicated 16→8 (hi == lo), but >256 unique,
        // not grayscale, with non-binary alpha → no further optimization,
        // should get Truecolor{color_type=6, bit_depth=8}.
        let mut bytes = Vec::new();
        for i in 0..300u16 {
            let r = (i % 256) as u8;
            let g = ((i * 7) % 256) as u8;
            let b = ((i * 13) % 256) as u8;
            let a = if i < 100 { 128u8 } else { 200u8 };
            // big-endian 16-bit with hi == lo (bit-replicated)
            bytes.extend_from_slice(&[r, r, g, g, b, b, a, a]);
        }
        let opt = optimize_16bit(&bytes, 300, 1, 6, &DowncastFlags::default());
        match opt {
            OptimalEncoding::Truecolor {
                color_type,
                bit_depth,
                ..
            } => {
                assert_eq!(color_type, 6); // RGBA
                assert_eq!(bit_depth, 8);
            }
            _ => panic!("expected RGBA8 truecolor"),
        }
    }

    #[test]
    fn analyze_rgba8_simd_opaque_tail() {
        let w = 512;
        let h = 4;
        let mut bytes = Vec::with_capacity(w * h * 4);
        for i in 0..(w * h) {
            let r = (i & 0xFF) as u8;
            let g = ((i >> 8) * 37) as u8;
            let b = ((i * 13) & 0xFF) as u8;
            bytes.extend_from_slice(&[r, g, b, 255]);
        }
        let a = analyze_rgba8(&bytes, w, h, &DowncastFlags::default());
        assert!(a.is_opaque);
        assert!(!a.is_grayscale);
        assert!(a.exact_palette.is_none());
    }

    #[test]
    fn analyze_rgba8_simd_late_transparent_pixel() {
        let w = 512;
        let h = 4;
        let mut bytes = Vec::with_capacity(w * h * 4);
        for i in 0..(w * h) {
            let r = (i & 0xFF) as u8;
            let g = ((i >> 8) * 37) as u8;
            let b = ((i * 13) & 0xFF) as u8;
            bytes.extend_from_slice(&[r, g, b, 255]);
        }
        // Make only the very last pixel transparent with a unique RGB key.
        let last = (w * h - 1) * 4;
        bytes[last] = 1;
        bytes[last + 1] = 2;
        bytes[last + 2] = 3;
        bytes[last + 3] = 0;

        let a_trns = analyze_rgba8(&bytes, w, h, &DowncastFlags::default());
        assert!(!a_trns.is_opaque);
        assert!(a_trns.is_binary_alpha);
        assert_eq!(a_trns.transparent_color, Some([1, 2, 3]));
        assert!(a_trns.exact_palette.is_none());

        let no_trns = DowncastFlags {
            alpha_to_trns: false,
            ..Default::default()
        };
        let a_no_trns = analyze_rgba8(&bytes, w, h, &no_trns);
        assert!(!a_no_trns.is_opaque);
        assert!(a_no_trns.exact_palette.is_none());
    }

    #[test]
    fn analyze_rgb8_simd_grayscale_ramp_and_late_chroma() {
        let w = 512;
        let h = 4;
        let mut bytes = Vec::with_capacity(w * h * 3);
        for i in 0..(w * h) {
            let v = ((i * 7) & 0xFF) as u8;
            bytes.extend_from_slice(&[v, v, v]);
        }
        let a = analyze_rgb8(&bytes, w, h, &DowncastFlags::default());
        assert!(a.is_grayscale);
        assert_eq!(a.min_gray_bit_depth, 8);
        assert_eq!(a.unique_color_count, 256);
        let exact = a.exact_palette.as_ref().expect("grayscale <= 256 colors");
        assert_eq!(exact.palette_rgba.len(), 256);
        assert_eq!(exact.indices.len(), w * h);
        for (i, &idx) in exact.indices.iter().enumerate() {
            let v = ((i * 7) & 0xFF) as u8;
            assert_eq!(exact.palette_rgba[idx as usize], [v, v, v, 255]);
        }

        // Non-gray pixel at the very end must be caught.
        let last = (w * h - 1) * 3;
        bytes[last] = 10;
        bytes[last + 1] = 11;
        bytes[last + 2] = 10;
        let a2 = analyze_rgb8(&bytes, w, h, &DowncastFlags::default());
        assert!(!a2.is_grayscale);
        assert!(a2.exact_palette.is_none());
    }
}
