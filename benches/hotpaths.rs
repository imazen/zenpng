//! Hot-path decode and encode microbenchmarks covering fixed per-image
//! overhead, row-0 unfiltering, SIMD downcast scans, and filter precomputation.
//!
//! Run without `-C target-cpu=native`:
//! `cargo bench --bench hotpaths`

use rgb::FromSlice;
use zenpng::{ApngEncodeConfig, ApngFrameInput, Compression, EncodeConfig, PngDecodeConfig};

fn photo_like_rgb(w: usize, h: usize, seed: u32) -> Vec<u8> {
    let mut v = Vec::with_capacity(w * h * 3);
    let mut s = seed;
    for y in 0..h {
        for x in 0..w {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            let n = (s & 15) as u8;
            v.push(((x * 3 + y) as u8).wrapping_add(n));
            v.push(((y * 5 + x / 2) as u8).wrapping_add((n >> 1) ^ 3));
            v.push((((x + y) * 2) as u8).wrapping_add(n >> 2));
        }
    }
    v
}

fn photo_like_rgba_opaque(w: usize, h: usize, seed: u32) -> Vec<u8> {
    let rgb = photo_like_rgb(w, h, seed);
    let mut v = Vec::with_capacity(w * h * 4);
    for px in rgb.as_chunks::<3>().0 {
        v.extend_from_slice(&[px[0], px[1], px[2], 255]);
    }
    v
}

fn photo_like_rgb_gray(w: usize, h: usize, seed: u32) -> Vec<u8> {
    let mut v = Vec::with_capacity(w * h * 3);
    let mut s = seed;
    for y in 0..h {
        for x in 0..w {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            let g = ((x + y * 3) as u8).wrapping_add((s & 7) as u8);
            v.extend_from_slice(&[g, g, g]);
        }
    }
    v
}

fn main() {
    let rgb64 = photo_like_rgb(64, 64, 0x1234_5678);
    let rgb256 = photo_like_rgb(256, 256, 0x9e37_79b9);
    let rgba512_opaque = photo_like_rgba_opaque(512, 512, 0x85eb_ca6b);
    let rgb512_gray = photo_like_rgb_gray(512, 512, 0xc2b2_ae35);
    let rgba1024 = photo_like_rgba_opaque(1024, 1024, 0x27d4_eb2f);

    let cfg_st = |effort: u32| {
        EncodeConfig::default()
            .with_compression(Compression::Effort(effort))
            .with_parallel(false)
    };
    let dec_st = PngDecodeConfig::default().with_max_threads(1);

    let png_rgb64 = zenpng::encode_rgb8(
        zenpixels::PixelView::from_imgref(
            imgref::ImgRef::new(rgb64.as_rgb(), 64, 64),
            zenpixels::ColorSpace::SRGB,
        )
        .unwrap(),
        None,
        &cfg_st(7),
        &enough::Unstoppable,
        &enough::Unstoppable,
    )
    .unwrap();
    let png_rgb256 = zenpng::encode_rgb8(
        zenpixels::PixelView::from_imgref(
            imgref::ImgRef::new(rgb256.as_rgb(), 256, 256),
            zenpixels::ColorSpace::SRGB,
        )
        .unwrap(),
        None,
        &cfg_st(7),
        &enough::Unstoppable,
        &enough::Unstoppable,
    )
    .unwrap();
    let png_rgba1024 = zenpng::encode_rgba8(
        zenpixels::PixelView::from_imgref(
            imgref::ImgRef::new(rgba1024.as_rgba(), 1024, 1024),
            zenpixels::ColorSpace::SRGB_ALPHA,
        )
        .unwrap(),
        None,
        &EncodeConfig::default()
            .with_compression(Compression::Effort(1))
            .with_downcast(zenpng::DowncastFlags::none())
            .with_parallel(false),
        &enough::Unstoppable,
        &enough::Unstoppable,
    )
    .unwrap();

    let apng_frame_px = photo_like_rgba_opaque(128, 128, 0x55aa_1337);
    let apng_frame = ApngFrameInput::new(
        zenpixels::PixelView::from_bytes(
            &apng_frame_px,
            128,
            128,
            zenpixels::PixelFormat::RGBA8_SRGB,
        )
        .unwrap(),
        1,
        30,
    );
    let apng_128x3 = zenpng::encode_apng(
        &[apng_frame.clone(), apng_frame.clone(), apng_frame],
        &ApngEncodeConfig::default(),
        None,
        &enough::Unstoppable,
        &enough::Unstoppable,
    )
    .unwrap();

    let result = zenbench::run_gated(zenbench::GateConfig::disabled(), |suite| {
        suite.compare("decode_hotpaths", move |g| {
            let p64 = png_rgb64.clone();
            let cfg = dec_st.clone();
            g.bench("decode_rgb8_64", move |b| {
                let p = p64.clone();
                let c = cfg.clone();
                b.iter(move || {
                    zenbench::black_box(
                        zenpng::decode(&p, &c, &enough::Unstoppable)
                            .unwrap()
                            .info
                            .width,
                    )
                })
            });

            let p256 = png_rgb256.clone();
            let cfg = dec_st.clone();
            g.bench("decode_rgb8_256", move |b| {
                let p = p256.clone();
                let c = cfg.clone();
                b.iter(move || {
                    zenbench::black_box(
                        zenpng::decode(&p, &c, &enough::Unstoppable)
                            .unwrap()
                            .info
                            .width,
                    )
                })
            });

            let p1024 = png_rgba1024.clone();
            let cfg = dec_st.clone();
            g.bench("decode_rgba8_1024", move |b| {
                let p = p1024.clone();
                let c = cfg.clone();
                b.iter(move || {
                    zenbench::black_box(
                        zenpng::decode(&p, &c, &enough::Unstoppable)
                            .unwrap()
                            .info
                            .width,
                    )
                })
            });

            let ap = apng_128x3.clone();
            let cfg = dec_st.clone();
            g.bench("decode_apng_128x3", move |b| {
                let p = ap.clone();
                let c = cfg.clone();
                b.iter(move || {
                    zenbench::black_box(
                        zenpng::decode_apng(&p, &c, &enough::Unstoppable)
                            .unwrap()
                            .frames
                            .len(),
                    )
                })
            });
        });

        suite.compare("encode_hotpaths", move |g| {
            let r64 = rgb64.clone();
            g.bench("encode_rgb8_64_e1", move |b| {
                let px = r64.clone();
                let cfg = cfg_st(1);
                b.iter(move || {
                    zenbench::black_box(
                        zenpng::encode_rgb8(
                            zenpixels::PixelView::from_imgref(
                                imgref::ImgRef::new(px.as_rgb(), 64, 64),
                                zenpixels::ColorSpace::SRGB,
                            )
                            .unwrap(),
                            None,
                            &cfg,
                            &enough::Unstoppable,
                            &enough::Unstoppable,
                        )
                        .unwrap()
                        .len(),
                    )
                })
            });

            let r256 = rgb256.clone();
            for (name, effort) in [
                ("encode_rgb8_256_e1", 1u32),
                ("encode_rgb8_256_e7", 7u32),
                ("encode_rgb8_256_e13", 13u32),
            ] {
                let px = r256.clone();
                g.bench(name, move |b| {
                    let px = px.clone();
                    let cfg = cfg_st(effort);
                    b.iter(move || {
                        zenbench::black_box(
                            zenpng::encode_rgb8(
                                zenpixels::PixelView::from_imgref(
                                    imgref::ImgRef::new(px.as_rgb(), 256, 256),
                                    zenpixels::ColorSpace::SRGB,
                                )
                                .unwrap(),
                                None,
                                &cfg,
                                &enough::Unstoppable,
                                &enough::Unstoppable,
                            )
                            .unwrap()
                            .len(),
                        )
                    })
                });
            }

            let rgba512 = rgba512_opaque.clone();
            for (name, effort) in [
                ("encode_rgba8_opaque_512_e1", 1u32),
                ("encode_rgba8_opaque_512_e7", 7u32),
            ] {
                let px = rgba512.clone();
                g.bench(name, move |b| {
                    let px = px.clone();
                    let cfg = cfg_st(effort);
                    b.iter(move || {
                        zenbench::black_box(
                            zenpng::encode_rgba8(
                                zenpixels::PixelView::from_imgref(
                                    imgref::ImgRef::new(px.as_rgba(), 512, 512),
                                    zenpixels::ColorSpace::SRGB_ALPHA,
                                )
                                .unwrap(),
                                None,
                                &cfg,
                                &enough::Unstoppable,
                                &enough::Unstoppable,
                            )
                            .unwrap()
                            .len(),
                        )
                    })
                });
            }

            let gray512 = rgb512_gray.clone();
            g.bench("encode_rgb8_gray_512_e1", move |b| {
                let px = gray512.clone();
                let cfg = cfg_st(1);
                b.iter(move || {
                    zenbench::black_box(
                        zenpng::encode_rgb8(
                            zenpixels::PixelView::from_imgref(
                                imgref::ImgRef::new(px.as_rgb(), 512, 512),
                                zenpixels::ColorSpace::SRGB,
                            )
                            .unwrap(),
                            None,
                            &cfg,
                            &enough::Unstoppable,
                            &enough::Unstoppable,
                        )
                        .unwrap()
                        .len(),
                    )
                })
            });
        });
    });

    zenbench::postprocess_result(&result);
}
