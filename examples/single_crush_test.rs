use enough::Unstoppable;
use zenpixels::{ChannelOrder, SampleType};

/// Test Crush level with various deadlines on a single image.
fn main() {
    let path = std::env::args().nth(1).unwrap_or_else(|| {
        format!(
            "{}/clic2025-1024/0d154749c7771f58e89ad343653ec4e20d6f037da829f47f5598e5d0a4ab61f0.png",
            std::env::var("CODEC_CORPUS_DIR")
                .unwrap_or_else(|_| "/home/lilith/work/codec-corpus".to_string())
        )
    });

    let source = std::fs::read(&path).unwrap();
    let decoded = zenpng::decode(&source, &zenpng::PngDecodeConfig::none(), &Unstoppable).unwrap();

    println!("{:<15} {:>10} {:>8}", "Deadline", "Size", "Time");
    println!("{}", "-".repeat(36));

    // Test various deadlines
    for deadline_ms in [
        None,
        Some(5_000u64),
        Some(10_000),
        Some(15_000),
        Some(30_000),
        Some(60_000),
    ] {
        let config = zenpng::EncodeConfig::default()
            .with_compression(zenpng::Compression::Crush)
            .with_source_gamma(decoded.info.source_gamma)
            .with_srgb_intent(decoded.info.srgb_intent)
            .with_chromaticities(decoded.info.chromaticities);

        let deadline: Box<dyn enough::Stop> = match deadline_ms {
            Some(ms) => Box::new(almost_enough::time::WithTimeout::new(
                Unstoppable,
                std::time::Duration::from_millis(ms),
            )),
            None => Box::new(Unstoppable),
        };

        let desc = decoded.pixels.format();
        let start = std::time::Instant::now();
        let encoded = match (desc.layout().order(), desc.layout().sample()) {
            (ChannelOrder::Rgb, SampleType::U8) => {
                let buf = pixel_conversion::to_pixels::<rgb::Rgb<u8>>(
                    &decoded.pixels,
                    zenpixels::PixelFormat::RGB8_SRGB,
                );
                zenpng::encode_rgb8(
                    zenpixels::PixelView::from_imgref(
                        buf.as_ref(),
                        zenpixels::ColorSpace::untagged(3, zenpixels::AlphaMode::None),
                    )
                    .unwrap(),
                    None,
                    &config,
                    &Unstoppable,
                    &*deadline,
                )
            }
            (ChannelOrder::Rgba, SampleType::U8) => {
                let buf = pixel_conversion::to_pixels::<rgb::Rgba<u8>>(
                    &decoded.pixels,
                    zenpixels::PixelFormat::RGBA8_SRGB,
                );
                zenpng::encode_rgba8(
                    zenpixels::PixelView::from_imgref(
                        buf.as_ref(),
                        zenpixels::ColorSpace::untagged(4, zenpixels::AlphaMode::Straight),
                    )
                    .unwrap(),
                    None,
                    &config,
                    &Unstoppable,
                    &*deadline,
                )
            }
            _ => panic!("unsupported format: {:?}", desc),
        };
        let elapsed = start.elapsed();

        let label = match deadline_ms {
            None => "unlimited".to_string(),
            Some(ms) => format!("{ms}ms"),
        };

        match encoded {
            Ok(data) => println!(
                "{:<15} {:>10} {:>7.2}s",
                label,
                data.len(),
                elapsed.as_secs_f64()
            ),
            Err(e) => println!("{:<15} ERR: {e}", label),
        }
    }

    println!("\nReference: ect -9 = 1,984,008 bytes");
}

#[path = "support/pixels.rs"]
mod pixel_conversion;
