//! Empirical validation of the curated sweep axes (`zenpng::sweep`) —
//! playbook patterns 6 + 14 + 15 (`zenjpeg/docs/VARIANT_GENERATION.md`).
//!
//! The **compression** axis is lossless, so its gates are: per-cell
//! decodability (pattern 14), EXACT pixel roundtrip (zero-tolerance as a
//! hard gate), and step liveness (every curated tier must change output
//! bytes vs the default somewhere). The **quantize** axis is the one
//! lossy axis — those cells palette-reduce the image, so they are NOT
//! held to exact roundtrip; their gates are decodability + liveness
//! (they must produce different bytes from the truecolor default).
//!
//! The corpus is synthetic (noise / checkerboard / palette-ish bands /
//! tiny) plus an odd 509×381 leg — PNG has no block grid, but odd widths
//! exercise the per-scanline filter/bpp edge paths (pattern 15's spirit).

use imgref::ImgRef;
use rgb::Rgb;
use zencodec::encode::{DecodeComplexity, EncodeParams, EncoderConfig};
use zencodec::estimate::ImageCharacteristics;
use zenpixels::PixelFormat;
use zenpng::sweep::{QuantBackend, SweepAxes, fingerprint, plan};
use zenpng::{
    DowncastFlags, PngCustomParams, PngDecodeConfig, PngEncoderConfig, decode, encode_rgb8,
};

struct Image {
    name: &'static str,
    w: usize,
    h: usize,
    rgb: Vec<u8>,
}

fn xorshift_noise(w: usize, h: usize, mut state: u32) -> Vec<u8> {
    (0..w * h * 3)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state >> 24) as u8
        })
        .collect()
}

fn checkerboard(w: usize, h: usize, block: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        for x in 0..w {
            let c = if ((x / block) + (y / block)).is_multiple_of(2) {
                255
            } else {
                0
            };
            v.extend_from_slice(&[c, c, c]);
        }
    }
    v
}

/// Banded low-color content (palette-friendly — the regime where the
/// strong tiers' filter/strategy search actually has choices).
fn bands(w: usize, h: usize) -> Vec<u8> {
    let palette: [[u8; 3]; 6] = [
        [220, 50, 47],
        [38, 139, 210],
        [133, 153, 0],
        [181, 137, 0],
        [42, 161, 152],
        [253, 246, 227],
    ];
    let mut v = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        for x in 0..w {
            let p = palette[((x / 17) + (y / 23)) % palette.len()];
            v.extend_from_slice(&p);
        }
    }
    v
}

fn corpus() -> Vec<Image> {
    vec![
        Image {
            name: "noise256",
            w: 256,
            h: 256,
            rgb: xorshift_noise(256, 256, 0x9e37_79b9),
        },
        Image {
            name: "checker256",
            w: 256,
            h: 256,
            rgb: checkerboard(256, 256, 8),
        },
        Image {
            name: "bands256",
            w: 256,
            h: 256,
            rgb: bands(256, 256),
        },
        Image {
            name: "odd509x381",
            w: 509,
            h: 381,
            rgb: bands(509, 381),
        },
        Image {
            name: "tiny48",
            w: 48,
            h: 48,
            rgb: xorshift_noise(48, 48, 0x1234_5678),
        },
    ]
}

#[test]
fn sweep_cells_decode_exactly_and_steps_are_live() {
    let p = plan(&SweepAxes::modes_full());
    assert_eq!(p.cells[0].id, "png-balanced");
    // The plan always carries every quantize cell (see
    // `modes_full_has_all_eight_quantize_cells`), but a cell can only be
    // *encoded* when its backend's feature is compiled in. Drop the cells whose
    // backend is absent in this build so the matrix below stays aligned; the CI
    // feature matrix exercises every backend in the jobs where it is enabled.
    let cells: Vec<_> = p
        .cells
        .iter()
        .filter(|c| match c.variant.quantize.as_ref().map(|q| q.backend) {
            None => true,
            Some(QuantBackend::Imagequant) => cfg!(feature = "imagequant"),
            Some(QuantBackend::Zenquant) => cfg!(feature = "quantize"),
        })
        .collect();
    let images = corpus();
    let mut failures: Vec<String> = Vec::new();
    // bytes[cell][image]
    let mut bytes: Vec<Vec<usize>> = Vec::new();

    for cell in &cells {
        let is_lossy = cell.variant.quantize.is_some();
        let mut row = Vec::new();
        for img in &images {
            let pixels: &[Rgb<u8>] = bytemuck::cast_slice(&img.rgb);
            let imgr = ImgRef::new(pixels, img.w, img.h);
            if !is_lossy {
                let image =
                    ImageCharacteristics::new(img.w as u32, img.h as u32, PixelFormat::RGB8_SRGB);
                let params = EncodeParams::new()
                    .with_decode_complexity(DecodeComplexity::Normal)
                    .with_custom(PngCustomParams::new().with_compression(cell.variant.compression));
                let point = PngEncoderConfig::new()
                    .try_resolve_operating_point_with(&params, &image)
                    .unwrap_or_else(|e| panic!("resolve {} on {}: {e:?}", cell.id, img.name));
                assert_eq!(
                    point.resolved_fingerprint(),
                    Some(fingerprint(&cell.variant)),
                    "sweep identity for {} on {}",
                    cell.id,
                    img.name
                );
            }
            let png = if is_lossy {
                // Quantize cells palette-reduce the image (lossy). Encode
                // via the variant's own path so the quantizer runs.
                cell.variant
                    .encode_png(
                        zenpixels::PixelView::from_imgref(imgr, zenpixels::ColorSpace::SRGB)
                            .unwrap(),
                        &enough::Unstoppable,
                        &enough::Unstoppable,
                    )
                    .unwrap_or_else(|e| panic!("encode {} on {}: {e:?}", cell.id, img.name))
            } else {
                // Truecolor (lossless) cells. Downcasting (RGB -> gray/
                // palette when representable) changes the decoded buffer
                // FORMAT, not the pixels; disable it so the exact-roundtrip
                // comparison stays byte-shaped. The identity check above
                // uses the variant's original downcast settings.
                let cfg = cell.variant.build().with_downcast(DowncastFlags::none());
                encode_rgb8(
                    zenpixels::PixelView::from_imgref(imgr, zenpixels::ColorSpace::SRGB).unwrap(),
                    None,
                    &cfg,
                    &enough::Unstoppable,
                    &enough::Unstoppable,
                )
                .unwrap_or_else(|e| panic!("encode {} on {}: {e:?}", cell.id, img.name))
            };
            // Pattern 14: every cell must decode…
            let out = decode(&png, &PngDecodeConfig::default(), &enough::Unstoppable)
                .unwrap_or_else(|e| panic!("UNDECODABLE {} on {}: {e:?}", cell.id, img.name));
            // …and the LOSSLESS cells must roundtrip EXACTLY (zero-
            // tolerance rule as a gate). Quantize cells are lossy by
            // construction, so the exact gate does not apply to them —
            // they only need to decode (above) and be live (below).
            if !is_lossy {
                let decoded = out
                    .pixels
                    .as_view()
                    .to_contiguous_bytes()
                    .unwrap()
                    .into_owned();
                if decoded != img.rgb {
                    failures.push(format!(
                        "LOSSLESS ROUNDTRIP MISMATCH: {} on {}",
                        cell.id, img.name
                    ));
                }
            }
            row.push(png.len());
        }
        bytes.push(row);
    }

    // Step liveness: every non-default tier must change bytes vs the
    // default somewhere in the corpus.
    for (ci, cell) in cells.iter().enumerate().skip(1) {
        if bytes[ci] == bytes[0] {
            failures.push(format!(
                "INERT STEP: {} byte-matched png-balanced on every image",
                cell.id
            ));
        }
    }
    // Soft sanity, hard-checked at the extremes: None is the largest
    // tier everywhere; Intense never loses to Fastest on compressible
    // content.
    let idx = |id: &str| cells.iter().position(|c| c.id == id).unwrap();
    let (none_i, fastest_i, intense_i) = (idx("png-none"), idx("png-fastest"), idx("png-intense"));
    for (ii, img) in images.iter().enumerate() {
        if bytes[none_i][ii] < bytes[fastest_i][ii] {
            failures.push(format!("uncompressed smaller than fastest on {}", img.name));
        }
    }
    let bands_i = images.iter().position(|i| i.name == "bands256").unwrap();
    if bytes[intense_i][bands_i] > bytes[fastest_i][bands_i] {
        failures.push("intense lost to fastest on palette-friendly content".into());
    }

    assert!(
        failures.is_empty(),
        "{} hard failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[cfg(feature = "__expert")]
#[test]
fn expert_overrides_diverge_from_the_base_sweep_identity() {
    use zenpng::sweep::SweepVariant;
    use zenpng::{Compression, InternalParams};

    let variant = SweepVariant {
        compression: Compression::Balanced,
        quantize: None,
    };
    let base = fingerprint(&variant);
    let mut params = InternalParams::default();
    assert_eq!(
        variant.fingerprint_with_internal_params(params.clone()),
        base
    );

    params.compression = Some(Compression::Effort(13));
    assert_eq!(
        variant.fingerprint_with_internal_params(params.clone()),
        base
    );
    params.compression = Some(Compression::Fast);
    let fast = variant.fingerprint_with_internal_params(params.clone());
    assert_ne!(fast, base);
    assert_eq!(
        fast,
        fingerprint(&SweepVariant {
            compression: Compression::Fast,
            quantize: None
        })
    );

    params.compression = None;
    params.parallel = Some(false);
    let explicit_serial = variant.fingerprint_with_internal_params(params.clone());
    params.parallel = Some(true);
    let explicit_parallel = variant.fingerprint_with_internal_params(params);
    assert_ne!(explicit_serial, base);
    assert_ne!(explicit_parallel, base);
    assert_ne!(explicit_parallel, explicit_serial);
}

#[cfg(feature = "quantize")]
#[test]
fn quality_gated_palettes_keep_their_own_identity() {
    use zencodec::encode::Fidelity;
    use zenpng::Compression;
    use zenpng::sweep::{QuantizeSpec, SweepVariant};

    let image = ImageCharacteristics::new(256, 256, PixelFormat::RGBA8_SRGB);
    let config = PngEncoderConfig::new();
    let params = EncodeParams::new().with_fidelity(Fidelity::codec_quality(0.0));
    let checked = config
        .try_resolve_operating_point_with(&params, &image)
        .unwrap();
    let legacy = |quality| {
        config
            .clone()
            .with_generic_quality(quality)
            .try_resolve_operating_point(&image)
            .unwrap()
            .resolved_fingerprint()
    };
    // Legacy values below zero run the same gate. Checked quality also
    // applies to buffered rows.
    assert_eq!(legacy(-1.0), legacy(0.0));
    assert_ne!(checked.resolved_fingerprint(), legacy(0.0));

    let forced = SweepVariant {
        compression: Compression::Balanced,
        quantize: Some(QuantizeSpec {
            backend: QuantBackend::Zenquant,
            max_colors: 256,
        }),
    };
    assert_ne!(checked.resolved_fingerprint(), Some(fingerprint(&forced)));
}
