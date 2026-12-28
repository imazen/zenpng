/// Benchmark joint deflate+quantization optimization across images and settings.
///
/// Usage: cargo run --release --features joint --example joint_bench [-- /path/to/png/dir]
///
/// Tests: standard Png vs PngJoint at varying tolerances, dither strengths,
/// and quality presets. Reports file size savings and MPE quality impact.
use std::path::{Path, PathBuf};
use std::time::Instant;

use imgref::ImgVec;
use rgb::Rgba;

use zenpng::{IndexedImage, Palette, PngDecoderConfig, PngEncoderConfig};

use zenquant::{OutputFormat, Quality, QuantizeConfig};

fn load_png_as_rgba(path: &Path) -> Option<ImgVec<Rgba<u8>>> {
    let data = std::fs::read(path).ok()?;
    let decoded = PngDecoderConfig::unlimited()
        .decode_request()
        .decode(&data)
        .ok()?;
    let w = decoded.info.width as usize;
    let h = decoded.info.height as usize;
    let rgba_img = pixel_conversion::to_pixels::<rgb::Rgba<u8>>(
        &decoded.pixels,
        zenpixels::PixelFormat::RGBA8_SRGB,
    );
    let pixels: Vec<Rgba<u8>> = rgba_img
        .as_ref()
        .buf()
        .iter()
        .map(|c| Rgba {
            r: c.r,
            g: c.g,
            b: c.b,
            a: c.a,
        })
        .collect();
    if pixels.len() == w * h {
        Some(ImgVec::new(pixels, w, h))
    } else {
        None
    }
}

struct EncResult {
    size: usize,
    mpe: Option<f32>,
    ssim2: Option<f32>,
    _elapsed_ms: u64,
}

fn encode_with_config(img: &ImgVec<Rgba<u8>>, quant_config: &QuantizeConfig) -> Option<EncResult> {
    let enc_config = PngEncoderConfig::default();
    let rgba_slice: &[zenquant::RGBA<u8>] = bytemuck::cast_slice(img.buf().as_slice());

    let start = Instant::now();
    let result =
        zenquant::quantize_rgba(rgba_slice, img.width(), img.height(), quant_config).ok()?;
    let rgb_entries: Vec<[u8; 3]> = result
        .palette_rgba()
        .iter()
        .map(|c| [c[0], c[1], c[2]])
        .collect();
    let alpha_entries: Vec<u8> = result.palette_rgba().iter().map(|c| c[3]).collect();
    let palette = Palette::new(rgb_entries).ok()?;
    let mut indexed = IndexedImage::new(
        img.width() as u32,
        img.height() as u32,
        result.indices(),
        palette.as_ref(),
    )
    .ok()?;
    if alpha_entries.iter().any(|&a| a < 255) {
        let trim = alpha_entries
            .iter()
            .rposition(|&a| a < 255)
            .map_or(0, |i| i + 1);
        indexed = indexed.with_alpha(&alpha_entries[..trim]).ok()?;
    }
    let data = enc_config.encode_request().encode_indexed(&indexed).ok()?;
    let elapsed_ms = start.elapsed().as_millis() as u64;

    let mpe_result = zenquant::_internals::compute_mpe_rgba(
        rgba_slice,
        result.palette_rgba(),
        result.indices(),
        img.width(),
        img.height(),
        None,
    );

    Some(EncResult {
        size: data.data().len(),
        mpe: Some(mpe_result.score),
        ssim2: Some(mpe_result.ssimulacra2_estimate),
        _elapsed_ms: elapsed_ms,
    })
}

fn collect_images(dir: &Path, max: usize) -> Vec<PathBuf> {
    let mut images = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "png") {
                images.push(path);
                if images.len() >= max {
                    break;
                }
            }
        }
    }
    images.sort();
    images
}

fn main() {
    let args: Vec<String> = std::env::args().collect();

    // Collect images from multiple sources
    let mut images: Vec<(String, ImgVec<Rgba<u8>>)> = Vec::new();

    // Synthetic gradient
    {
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
        images.push(("gradient-256".into(), ImgVec::new(pixels, 256, 256)));
    }

    // Load from directory or default corpus paths
    let dirs: Vec<PathBuf> = if args.len() > 1 {
        vec![PathBuf::from(&args[1])]
    } else {
        {
            let base = std::env::var("CODEC_CORPUS_DIR")
                .unwrap_or_else(|_| "/home/lilith/work/codec-corpus".to_string());
            vec![
                PathBuf::from(format!("{base}/imageflow/test_inputs")),
                PathBuf::from(format!("{base}/kadid10k")),
                PathBuf::from(format!("{base}/CID22/CID22-512/validation")),
            ]
        }
    };

    for dir in &dirs {
        let dir_name = dir.to_string_lossy();
        let limit = if dir_name.contains("kadid") || dir_name.contains("CID22") {
            10
        } else {
            20
        };
        for path in collect_images(dir, limit) {
            if let Some(img) = load_png_as_rgba(&path) {
                let name = path.file_stem().unwrap().to_string_lossy().to_string();
                // Skip very large images (>2MP) to keep bench manageable
                if img.width() * img.height() > 2_000_000 {
                    continue;
                }
                images.push((name, img));
            }
        }
    }

    eprintln!("Loaded {} images\n", images.len());

    // === Test 1: Tolerance sweep at default settings ===
    println!("=== Tolerance sweep (Png dither=0.5 vs PngJoint dither=0.3) ===");
    println!(
        "{:30} {:>5} {:>8} {:>8} {:>7} {:>7} {:>7} {:>7} {:>7}",
        "Image", "tol", "std", "joint", "save%", "ss2_s", "ss2_z", "Δss2", "mpe_z"
    );
    println!("{}", "-".repeat(110));

    for tol in [0.005, 0.01, 0.015, 0.02, 0.03] {
        let mut total_std = 0usize;
        let mut total_joint = 0usize;

        for (name, img) in &images {
            let std_config =
                QuantizeConfig::new(OutputFormat::Png).with_compute_quality_metric(true);
            let joint_config = QuantizeConfig::new(OutputFormat::PngJoint)
                ._with_joint_tolerance(tol)
                .with_compute_quality_metric(true);

            let std_res = match encode_with_config(img, &std_config) {
                Some(r) => r,
                None => continue,
            };
            let joint_res = match encode_with_config(img, &joint_config) {
                Some(r) => r,
                None => continue,
            };

            total_std += std_res.size;
            total_joint += joint_res.size;

            let save = (1.0 - joint_res.size as f64 / std_res.size as f64) * 100.0;
            let delta_ss2 = match (std_res.ssim2, joint_res.ssim2) {
                (Some(s), Some(z)) => Some(z - s),
                _ => None,
            };
            println!(
                "{:30} {:5.3} {:>8} {:>8} {:>+6.1}% {:>7} {:>7} {:>7} {:>7}",
                truncate_name(name, 30),
                tol,
                std_res.size,
                joint_res.size,
                save,
                fmt_ss2(std_res.ssim2),
                fmt_ss2(joint_res.ssim2),
                delta_ss2.map_or("  n/a".into(), |d| format!("{:+.1}", d)),
                fmt_mpe(joint_res.mpe),
            );
        }

        let save = (1.0 - total_joint as f64 / total_std as f64) * 100.0;
        println!(
            "{:30} {:5.3} {:>8} {:>8} {:>+6.1}%",
            "** TOTAL **", tol, total_std, total_joint, save
        );
        println!();
    }

    // === Test 2: Dither strength sweep at tol=0.01 ===
    println!("\n=== Dither strength sweep (tol=0.01) ===");
    println!(
        "{:30} {:>7} {:>8} {:>8} {:>7} {:>7} {:>7}",
        "Image", "dither", "std", "joint", "save%", "mpe_z", "ss2_z"
    );
    println!("{}", "-".repeat(95));

    for dither_str in [0.0_f32, 0.25, 0.5, 0.75, 1.0] {
        let mut total_std = 0usize;
        let mut total_joint = 0usize;

        for (name, img) in &images {
            let base_std = if dither_str == 0.0 {
                QuantizeConfig::new(OutputFormat::Png)._with_no_dither()
            } else {
                QuantizeConfig::new(OutputFormat::Png)._with_dither_strength(dither_str)
            };
            let base_joint = if dither_str == 0.0 {
                QuantizeConfig::new(OutputFormat::PngJoint)
                    ._with_no_dither()
                    ._with_joint_tolerance(0.01)
            } else {
                QuantizeConfig::new(OutputFormat::PngJoint)
                    ._with_dither_strength(dither_str)
                    ._with_joint_tolerance(0.01)
            };

            let std_res = match encode_with_config(img, &base_std) {
                Some(r) => r,
                None => continue,
            };
            let joint_res = match encode_with_config(img, &base_joint) {
                Some(r) => r,
                None => continue,
            };

            total_std += std_res.size;
            total_joint += joint_res.size;

            let save = (1.0 - joint_res.size as f64 / std_res.size as f64) * 100.0;
            println!(
                "{:30} {:>7.2} {:>8} {:>8} {:>+6.1}% {:>7} {:>7}",
                truncate_name(name, 30),
                dither_str,
                std_res.size,
                joint_res.size,
                save,
                fmt_mpe(joint_res.mpe),
                fmt_ss2(joint_res.ssim2),
            );
        }

        let save = (1.0 - total_joint as f64 / total_std as f64) * 100.0;
        println!(
            "{:30} {:>7.2} {:>8} {:>8} {:>+6.1}%",
            "** TOTAL **", dither_str, total_std, total_joint, save
        );
        println!();
    }

    // === Test 3: Quality preset comparison at tol=0.01 ===
    println!("\n=== Quality preset comparison (tol=0.01) ===");
    println!(
        "{:30} {:>8} {:>8} {:>7}   {:>8} {:>8} {:>7}",
        "Image", "fast_s", "fast_z", "fsave%", "best_s", "best_z", "bsave%"
    );
    println!("{}", "-".repeat(105));

    let mut ft_std = 0usize;
    let mut ft_joint = 0usize;
    let mut bt_std = 0usize;
    let mut bt_joint = 0usize;

    for (name, img) in &images {
        let fast_std = QuantizeConfig::new(OutputFormat::Png).with_quality(Quality::Fast);
        let fast_joint = QuantizeConfig::new(OutputFormat::PngJoint)
            .with_quality(Quality::Fast)
            ._with_joint_tolerance(0.01);
        let best_std = QuantizeConfig::new(OutputFormat::Png).with_quality(Quality::Best);
        let best_joint = QuantizeConfig::new(OutputFormat::PngJoint)
            .with_quality(Quality::Best)
            ._with_joint_tolerance(0.01);

        let fs = match encode_with_config(img, &fast_std) {
            Some(r) => r,
            None => continue,
        };
        let fz = match encode_with_config(img, &fast_joint) {
            Some(r) => r,
            None => continue,
        };
        let bs = match encode_with_config(img, &best_std) {
            Some(r) => r,
            None => continue,
        };
        let bz = match encode_with_config(img, &best_joint) {
            Some(r) => r,
            None => continue,
        };

        ft_std += fs.size;
        ft_joint += fz.size;
        bt_std += bs.size;
        bt_joint += bz.size;

        let fs_save = (1.0 - fz.size as f64 / fs.size as f64) * 100.0;
        let bs_save = (1.0 - bz.size as f64 / bs.size as f64) * 100.0;

        println!(
            "{:30} {:>8} {:>8} {:>+6.1}% {:>7} {:>8} {:>8} {:>+6.1}%",
            truncate_name(name, 30),
            fs.size,
            fz.size,
            fs_save,
            "",
            bs.size,
            bz.size,
            bs_save,
        );
    }

    println!(
        "{:30} {:>8} {:>8} {:>+6.1}% {:>7} {:>8} {:>8} {:>+6.1}%",
        "** TOTAL **",
        ft_std,
        ft_joint,
        (1.0 - ft_joint as f64 / ft_std as f64) * 100.0,
        "",
        bt_std,
        bt_joint,
        (1.0 - bt_joint as f64 / bt_std as f64) * 100.0,
    );

    // === Test 4: PngMinSize vs PngJoint vs Png ===
    println!("\n\n=== PngMinSize vs PngJoint vs Png (tol=0.01) ===");
    println!(
        "{:30} {:>8} {:>8} {:>8} {:>7} {:>7} {:>7} {:>7} {:>7}",
        "Image", "png", "joint", "minsize", "z_sav%", "m_sav%", "ss2_p", "ss2_z", "ss2_m"
    );
    println!("{}", "-".repeat(120));

    let mut ms_total_png = 0usize;
    let mut ms_total_joint = 0usize;
    let mut ms_total_minsize = 0usize;

    for (name, img) in &images {
        let png_config = QuantizeConfig::new(OutputFormat::Png).with_compute_quality_metric(true);
        let joint_config = QuantizeConfig::new(OutputFormat::PngJoint)
            ._with_joint_tolerance(0.01)
            .with_compute_quality_metric(true);
        let minsize_config = QuantizeConfig::new(OutputFormat::PngMinSize)
            ._with_joint_tolerance(0.01)
            .with_compute_quality_metric(true);

        let png_res = match encode_with_config(img, &png_config) {
            Some(r) => r,
            None => continue,
        };
        let joint_res = match encode_with_config(img, &joint_config) {
            Some(r) => r,
            None => continue,
        };
        let minsize_res = match encode_with_config(img, &minsize_config) {
            Some(r) => r,
            None => continue,
        };

        ms_total_png += png_res.size;
        ms_total_joint += joint_res.size;
        ms_total_minsize += minsize_res.size;

        let z_save = (1.0 - joint_res.size as f64 / png_res.size as f64) * 100.0;
        let m_save = (1.0 - minsize_res.size as f64 / png_res.size as f64) * 100.0;
        println!(
            "{:30} {:>8} {:>8} {:>8} {:>+6.1}% {:>+6.1}% {:>7} {:>7} {:>7}",
            truncate_name(name, 30),
            png_res.size,
            joint_res.size,
            minsize_res.size,
            z_save,
            m_save,
            fmt_ss2(png_res.ssim2),
            fmt_ss2(joint_res.ssim2),
            fmt_ss2(minsize_res.ssim2),
        );
    }

    let z_save = (1.0 - ms_total_joint as f64 / ms_total_png as f64) * 100.0;
    let m_save = (1.0 - ms_total_minsize as f64 / ms_total_png as f64) * 100.0;
    println!(
        "{:30} {:>8} {:>8} {:>8} {:>+6.1}% {:>+6.1}%",
        "** TOTAL **", ms_total_png, ms_total_joint, ms_total_minsize, z_save, m_save
    );

    // === Test 5: target_ssim2 interaction ===
    println!("\n\n=== target_ssim2 interaction (tol=0.01) ===");
    println!(
        "{:30} {:>6} {:>8} {:>8} {:>7} {:>7} {:>7}",
        "Image", "tgt_s2", "std", "joint", "save%", "mpe_z", "ss2_z"
    );
    println!("{}", "-".repeat(90));

    for target in [90.0_f32, 80.0, 70.0] {
        let mut total_std = 0usize;
        let mut total_joint = 0usize;

        for (name, img) in &images {
            let std_config = QuantizeConfig::new(OutputFormat::Png).with_target_ssim2(target);
            let joint_config = QuantizeConfig::new(OutputFormat::PngJoint)
                .with_target_ssim2(target)
                ._with_joint_tolerance(0.01);

            let std_res = match encode_with_config(img, &std_config) {
                Some(r) => r,
                None => continue,
            };
            let joint_res = match encode_with_config(img, &joint_config) {
                Some(r) => r,
                None => continue,
            };

            total_std += std_res.size;
            total_joint += joint_res.size;

            let save = (1.0 - joint_res.size as f64 / std_res.size as f64) * 100.0;
            println!(
                "{:30} {:>6.1} {:>8} {:>8} {:>+6.1}% {:>7} {:>7}",
                truncate_name(name, 30),
                target,
                std_res.size,
                joint_res.size,
                save,
                fmt_mpe(joint_res.mpe),
                fmt_ss2(joint_res.ssim2),
            );
        }

        let save = (1.0 - total_joint as f64 / total_std as f64) * 100.0;
        println!(
            "{:30} {:>6.1} {:>8} {:>8} {:>+6.1}%",
            "** TOTAL **", target, total_std, total_joint, save
        );
        println!();
    }

    // === Test 6: Dither mode comparison for PngMinSize ===
    println!("\n\n=== PngMinSize dither mode comparison (tol=0.01) ===");
    println!(
        "{:30} {:>10} {:>8} {:>7} {:>7}",
        "Image", "dither", "size", "ss2", "mpe"
    );
    println!("{}", "-".repeat(75));

    type DitherMode = (&'static str, fn(QuantizeConfig) -> QuantizeConfig);
    let dither_modes: &[DitherMode] = &[
        ("BlueNoise", |c| c), // PngMinSize default
        ("Linear", |c| c._with_linear_dither()),
        ("Linear+d0.2", |c| {
            c._with_linear_dither()._with_dither_strength(0.2)
        }),
        ("Linear+d0.3", |c| {
            c._with_linear_dither()._with_dither_strength(0.3)
        }),
        ("Adaptive", |c| {
            c._with_adaptive_dither()._with_dither_strength(0.1)
        }),
        ("Adaptive+d0.3", |c| {
            c._with_adaptive_dither()._with_dither_strength(0.3)
        }),
        ("SierraLite", |c| {
            c._with_sierra_lite_dither()._with_dither_strength(0.1)
        }),
        ("None", |c| c._with_no_dither()),
    ];

    // Track totals per mode
    let mut mode_totals: Vec<(String, usize)> = dither_modes
        .iter()
        .map(|(n, _)| (n.to_string(), 0))
        .collect();

    for (name, img) in &images {
        for (i, (mode_name, apply_fn)) in dither_modes.iter().enumerate() {
            let config = apply_fn(
                QuantizeConfig::new(OutputFormat::PngMinSize)
                    ._with_joint_tolerance(0.01)
                    .with_compute_quality_metric(true),
            );

            let res = match encode_with_config(img, &config) {
                Some(r) => r,
                None => continue,
            };

            mode_totals[i].1 += res.size;

            println!(
                "{:30} {:>10} {:>8} {:>7} {:>7}",
                if i == 0 {
                    truncate_name(name, 30)
                } else {
                    String::new()
                },
                mode_name,
                res.size,
                fmt_ss2(res.ssim2),
                fmt_mpe(res.mpe),
            );
        }
        println!();
    }

    println!("--- TOTALS ---");
    for (mode_name, total) in &mode_totals {
        println!("{:>10}: {:>8}", mode_name, total);
    }
}

fn truncate_name(name: &str, max: usize) -> String {
    if name.len() <= max {
        name.to_string()
    } else {
        format!("{}…", &name[..max - 1])
    }
}

fn fmt_mpe(mpe: Option<f32>) -> String {
    mpe.map_or("  n/a".into(), |v| format!("{:.4}", v))
}

fn fmt_ss2(ss2: Option<f32>) -> String {
    ss2.map_or("  n/a".into(), |v| format!("{:.1}", v))
}

#[path = "support/pixels.rs"]
mod pixel_conversion;
