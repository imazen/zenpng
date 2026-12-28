//! Comprehensive bit-exact parity tests for zero-copy strided `decode_into_*`,
//! `push_decoder`, and `PngStreamingDecoder` across all PNG color types, bit
//! depths, `tRNS`, `cICP`, Adam7 interlacing, stored blocks, `iDOT`, odd widths,
//! strided/sub-image/clipped destination buffers, 1t & 2t threading, and all
//! SIMD token permutations.

use std::borrow::Cow;

use enough::Unstoppable;
use imgref::{Img, ImgExtMut, ImgRefMut, ImgVec};
use linear_srgb::default::srgb_u8_to_linear;
use rgb::{Gray, Rgb, Rgba};
use zencodec::decode::{
    DecodeJob, DecodeRowSink, DecoderConfig, RowStrip, SinkError, StreamingDecode,
};
use zencodec::{ResourceLimits, ThreadingPolicy};
use zenpixels::{PixelBuf, PixelFormat, PixelViewMut};
use zenpng::{Compression, PngDecoderConfig, PngEncoderConfig};

fn write_chunk(out: &mut Vec<u8>, tag: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(body);
    let crc = zenflate::crc32(zenflate::crc32(0, tag), body);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// Build a PNG with arbitrary color type, bit depth, optional PLTE/tRNS/cICP,
/// and either compressed or stored-block zlib payload.
#[allow(clippy::too_many_arguments)]
fn build_png(
    w: u32,
    h: u32,
    bd: u8,
    ct: u8,
    plte: Option<&[u8]>,
    trns: Option<&[u8]>,
    cicp: Option<[u8; 4]>,
    raw_filtered: &[u8],
    stored: bool,
) -> Vec<u8> {
    let mut out = vec![137, 80, 78, 71, 13, 10, 26, 10];
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&w.to_be_bytes());
    ihdr[4..8].copy_from_slice(&h.to_be_bytes());
    ihdr[8] = bd;
    ihdr[9] = ct;
    write_chunk(&mut out, b"IHDR", &ihdr);
    if let Some(c) = cicp {
        write_chunk(&mut out, b"cICP", &c);
    }
    if let Some(p) = plte {
        write_chunk(&mut out, b"PLTE", p);
    }
    if let Some(t) = trns {
        write_chunk(&mut out, b"tRNS", t);
    }
    let zlib = if stored {
        let mut z = Vec::with_capacity(raw_filtered.len() + 64);
        z.extend_from_slice(&[0x78, 0x01]); // zlib header
        let mut off = 0;
        while off < raw_filtered.len() || (off == 0 && raw_filtered.is_empty()) {
            let chunk_len = (raw_filtered.len() - off).min(65535);
            let is_final = off + chunk_len >= raw_filtered.len();
            z.push(if is_final { 1 } else { 0 });
            z.extend_from_slice(&(chunk_len as u16).to_le_bytes());
            z.extend_from_slice(&(!(chunk_len as u16)).to_le_bytes());
            z.extend_from_slice(&raw_filtered[off..off + chunk_len]);
            off += chunk_len;
            if is_final {
                break;
            }
        }
        let adler = zenflate::adler32(1, raw_filtered);
        z.extend_from_slice(&adler.to_be_bytes());
        z
    } else {
        let mut comp = zenflate::Compressor::new(zenflate::CompressionLevel::new(4));
        let mut z = vec![0u8; zenflate::Compressor::zlib_compress_bound(raw_filtered.len())];
        let n = comp
            .zlib_compress(raw_filtered, &mut z, Unstoppable)
            .unwrap();
        z.truncate(n);
        z
    };
    write_chunk(&mut out, b"IDAT", &zlib);
    write_chunk(&mut out, b"IEND", &[]);
    out
}

/// Apply all 5 PNG filters rotating by row index to exercise None/Sub/Up/Avg/Paeth.
fn filter_rows_rotating(raw_rows: &[Vec<u8>], bpp: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let row_len = raw_rows[0].len();
    let zeros = vec![0u8; row_len];
    for (y, row) in raw_rows.iter().enumerate() {
        let prev = if y == 0 { &zeros } else { &raw_rows[y - 1] };
        let ft = (y % 5) as u8;
        out.push(ft);
        for x in 0..row_len {
            let cur = row[x];
            let a = if x >= bpp { row[x - bpp] } else { 0 };
            let b = prev[x];
            let c = if x >= bpp { prev[x - bpp] } else { 0 };
            let f = match ft {
                0 => cur,
                1 => cur.wrapping_sub(a),
                2 => cur.wrapping_sub(b),
                3 => cur.wrapping_sub(((a as u16 + b as u16) >> 1) as u8),
                4 => {
                    let p = a as i32 + b as i32 - c as i32;
                    let pa = (p - a as i32).abs();
                    let pb = (p - b as i32).abs();
                    let pc = (p - c as i32).abs();
                    let pr = if pa <= pb && pa <= pc {
                        a
                    } else if pb <= pc {
                        b
                    } else {
                        c
                    };
                    cur.wrapping_sub(pr)
                }
                _ => unreachable!(),
            };
            out.push(f);
        }
    }
    out
}

/// Reference conversions matching the original `decode() -> convert` implementation.
fn ref_convert_srgb(pixels: &PixelBuf, target: PixelFormat) -> PixelBuf {
    let layout = pixels.format().layout();
    let nominal = if layout.order().is_gray_family() {
        zenpixels::ColorSpace::GRAY_SRGB
    } else {
        zenpixels::ColorSpace::SRGB
    }
    .with_alpha(pixels.format().color().alpha());
    let src_fmt = PixelFormat::new(layout, nominal).unwrap();
    let src_view = pixels.as_view();
    let view = zenpixels::PixelView::new(
        src_view.as_strided().unwrap().0,
        src_view.width(),
        src_view.height(),
        src_view.as_strided().unwrap().1,
        &src_fmt,
    )
    .unwrap();
    zenpixels_convert::PixelPlan::convert_with_peak(
        &view,
        &target,
        &zenpixels_convert::ConvertPolicy::permissive(),
        zenpixels::PeakSource::Declared,
    )
    .unwrap()
}

fn ref_rgb8(pixels: PixelBuf) -> Vec<Rgb<u8>> {
    ref_convert_srgb(&pixels, PixelFormat::RGB8_SRGB)
        .into_imgvec::<Rgb<u8>>()
        .unwrap()
        .pixels()
        .collect()
}

fn ref_rgb16(pixels: PixelBuf) -> Vec<Rgb<u16>> {
    use zenpixels::{ChannelOrder, GrayAlpha16, SampleType};
    let layout = pixels.format().layout();
    match (layout.sample(), layout.order()) {
        (SampleType::U16, ChannelOrder::Rgb) => pixels
            .as_view()
            .as_imgref::<Rgb<u16>>()
            .unwrap()
            .pixels()
            .collect(),
        (SampleType::U16, ChannelOrder::Rgba) => pixels
            .as_view()
            .as_imgref::<Rgba<u16>>()
            .unwrap()
            .pixels()
            .map(|p| Rgb::new(p.r, p.g, p.b))
            .collect(),
        (SampleType::U16, ChannelOrder::Gray) => pixels
            .as_view()
            .as_imgref::<Gray<u16>>()
            .unwrap()
            .pixels()
            .map(|p| {
                let v = p.value();
                Rgb::new(v, v, v)
            })
            .collect(),
        (SampleType::U16, ChannelOrder::GrayAlpha) => pixels
            .as_view()
            .as_imgref::<GrayAlpha16>()
            .unwrap()
            .pixels()
            .map(|p| Rgb::new(p.v, p.v, p.v))
            .collect(),
        _ => ref_rgb8(pixels)
            .into_iter()
            .map(|p| Rgb::new(p.r as u16 * 257, p.g as u16 * 257, p.b as u16 * 257))
            .collect(),
    }
}

fn ref_rgb_f32(pixels: PixelBuf) -> Vec<Rgb<f32>> {
    ref_rgb8(pixels)
        .into_iter()
        .map(|p| {
            Rgb::new(
                srgb_u8_to_linear(p.r),
                srgb_u8_to_linear(p.g),
                srgb_u8_to_linear(p.b),
            )
        })
        .collect()
}

fn ref_rgba_f32(pixels: PixelBuf) -> Vec<Rgba<f32>> {
    ref_convert_srgb(&pixels, PixelFormat::RGBA8_SRGB)
        .into_imgvec::<Rgba<u8>>()
        .unwrap()
        .pixels()
        .map(|p| {
            Rgba::new(
                srgb_u8_to_linear(p.r),
                srgb_u8_to_linear(p.g),
                srgb_u8_to_linear(p.b),
                p.a as f32 / 255.0,
            )
        })
        .collect()
}

fn ref_gray_f32(pixels: PixelBuf) -> Vec<Gray<f32>> {
    ref_convert_srgb(&pixels, PixelFormat::GRAY8_SRGB)
        .into_imgvec::<Gray<u8>>()
        .unwrap()
        .pixels()
        .map(|p| Gray::new(srgb_u8_to_linear(p.value())))
        .collect()
}

fn assert_all_decode_into_targets_match(label: &str, png_bytes: &[u8]) {
    assert_decode_into_targets(label, png_bytes, true);
}

fn assert_decode_into_targets(label: &str, png_bytes: &[u8], srgb: bool) {
    let base_dec = PngDecoderConfig::new();
    let ref_out = PngDecoderConfig::decode(&base_dec, png_bytes).unwrap();
    let ref_info = ref_out.info().clone();
    let w = ref_info.width as usize;
    let h = ref_info.height as usize;

    let expected_rgb8 = ref_rgb8(
        PngDecoderConfig::decode(&base_dec, png_bytes)
            .unwrap()
            .into_buffer(),
    );
    let expected_rgb16 = ref_rgb16(
        PngDecoderConfig::decode(&base_dec, png_bytes)
            .unwrap()
            .into_buffer(),
    );
    let expected_rgb_f32 = if srgb {
        ref_rgb_f32(
            PngDecoderConfig::decode(&base_dec, png_bytes)
                .unwrap()
                .into_buffer(),
        )
    } else {
        vec![Rgb::new(-1.0f32, -2.0, -3.0); w * h]
    };
    let expected_rgba_f32 = if srgb {
        ref_rgba_f32(
            PngDecoderConfig::decode(&base_dec, png_bytes)
                .unwrap()
                .into_buffer(),
        )
    } else {
        vec![Rgba::new(-1.0f32, -2.0, -3.0, -4.0); w * h]
    };
    let expected_gray_f32 = if srgb {
        ref_gray_f32(
            PngDecoderConfig::decode(&base_dec, png_bytes)
                .unwrap()
                .into_buffer(),
        )
    } else {
        vec![Gray::new(-9.0f32); w * h]
    };

    for (tname, policy) in [
        ("1t", ThreadingPolicy::Sequential),
        ("2t", ThreadingPolicy::Parallel),
    ] {
        let dec = PngDecoderConfig::new().with_threading(policy);

        // 1. Exact packed buffers
        let mut dst8 = ImgVec::new(vec![Rgb::new(0xA5, 0x5A, 0xCC); w * h], w, h);
        let info8 = dec
            .decode_into_rgb8(
                png_bytes,
                zenpixels::PixelViewMut::from_imgref_mut(
                    dst8.as_mut(),
                    zenpixels::ColorSpace::untagged(3, zenpixels::AlphaMode::None),
                )
                .unwrap(),
            )
            .unwrap();
        assert_eq!(
            (info8.width, info8.height, info8.has_alpha),
            (ref_info.width, ref_info.height, ref_info.has_alpha),
            "{label}/{tname} rgb8 info"
        );
        assert_eq!(
            dst8.buf(),
            expected_rgb8.as_slice(),
            "{label}/{tname} rgb8 packed"
        );

        let mut dst16 = ImgVec::new(vec![Rgb::new(0xBEEF, 0xCAFE, 0x1234); w * h], w, h);
        let info16 = dec
            .decode_into_rgb16(
                png_bytes,
                zenpixels::PixelViewMut::from_imgref_mut(
                    dst16.as_mut(),
                    zenpixels::ColorSpace::untagged(3, zenpixels::AlphaMode::None),
                )
                .unwrap(),
            )
            .unwrap();
        assert_eq!(
            (info16.width, info16.height),
            (ref_info.width, ref_info.height)
        );
        assert_eq!(
            dst16.buf(),
            expected_rgb16.as_slice(),
            "{label}/{tname} rgb16 packed"
        );

        let check_float = |result: Result<zencodec::ImageInfo, whereat::At<zenpng::PngError>>,
                           target: &str| {
            if srgb {
                result.unwrap();
            } else {
                assert!(
                    matches!(
                        result.unwrap_err().error(),
                        zenpng::PngError::InvalidInput(_)
                    ),
                    "{label}/{tname} {target}_f32 refusal"
                );
            }
        };

        let mut dst_rf = ImgVec::new(vec![Rgb::new(-1.0f32, -2.0, -3.0); w * h], w, h);
        let result = dec.decode_into_rgb_f32(
            png_bytes,
            zenpixels::PixelViewMut::from_imgref_mut(
                dst_rf.as_mut(),
                zenpixels::ColorSpace::untagged(3, zenpixels::AlphaMode::None),
            )
            .unwrap(),
        );
        check_float(result, "rgb");
        assert_eq!(
            dst_rf.buf(),
            expected_rgb_f32.as_slice(),
            "{label}/{tname} rgb_f32 packed"
        );

        let mut dst_af = ImgVec::new(vec![Rgba::new(-1.0f32, -2.0, -3.0, -4.0); w * h], w, h);
        let result = dec.decode_into_rgba_f32(
            png_bytes,
            zenpixels::PixelViewMut::from_imgref_mut(
                dst_af.as_mut(),
                zenpixels::ColorSpace::untagged(4, zenpixels::AlphaMode::Straight),
            )
            .unwrap(),
        );
        check_float(result, "rgba");
        assert_eq!(
            dst_af.buf(),
            expected_rgba_f32.as_slice(),
            "{label}/{tname} rgba_f32 packed"
        );

        let mut dst_gf = ImgVec::new(vec![Gray::new(-9.0f32); w * h], w, h);
        let result = dec.decode_into_gray_f32(
            png_bytes,
            zenpixels::PixelViewMut::from_imgref_mut(
                dst_gf.as_mut(),
                zenpixels::ColorSpace::untagged(1, zenpixels::AlphaMode::None),
            )
            .unwrap(),
        );
        check_float(result, "gray");
        assert_eq!(
            dst_gf.buf(),
            expected_gray_f32.as_slice(),
            "{label}/{tname} gray_f32 packed"
        );

        // 2. Strided buffer with sentinel padding (no trailing pad on last row via sub_image!)
        let pad_x = 7usize;
        let pad_y = 3usize;
        let sentinel8 = Rgb::new(0xDE, 0xAD, 0xBE);
        let mut full = vec![sentinel8; (h + pad_y) * (w + pad_x)];
        {
            let mut img = ImgRefMut::new_stride(&mut full, w, h, w + pad_x);
            dec.decode_into_rgb8(
                png_bytes,
                zenpixels::PixelViewMut::from_imgref_mut(
                    img.as_mut(),
                    zenpixels::ColorSpace::untagged(3, zenpixels::AlphaMode::None),
                )
                .unwrap(),
            )
            .unwrap();
        }
        for y in 0..h {
            for x in 0..w {
                assert_eq!(
                    full[y * (w + pad_x) + x],
                    expected_rgb8[y * w + x],
                    "{label}/{tname} strided pixel ({x},{y})"
                );
            }
            for x in w..w + pad_x {
                assert_eq!(
                    full[y * (w + pad_x) + x],
                    sentinel8,
                    "{label}/{tname} strided pad clobbered at ({x},{y})"
                );
            }
        }
        for y in h..h + pad_y {
            for x in 0..w + pad_x {
                assert_eq!(
                    full[y * (w + pad_x) + x],
                    sentinel8,
                    "{label}/{tname} extra row clobbered at ({x},{y})"
                );
            }
        }

        // 3. Clipped smaller destination (w/2 x h/2)
        if w >= 4 && h >= 4 {
            let cw = w / 2;
            let ch = h / 2;
            let mut small8 = ImgVec::new(vec![sentinel8; cw * ch], cw, ch);
            dec.decode_into_rgb8(
                png_bytes,
                zenpixels::PixelViewMut::from_imgref_mut(
                    small8.as_mut(),
                    zenpixels::ColorSpace::untagged(3, zenpixels::AlphaMode::None),
                )
                .unwrap(),
            )
            .unwrap();
            for y in 0..ch {
                for x in 0..cw {
                    assert_eq!(
                        small8[(x, y)],
                        expected_rgb8[y * w + x],
                        "{label}/{tname} clipped rgb8 ({x},{y})"
                    );
                }
            }

            let mut small16 = ImgVec::new(vec![Rgb::new(0u16, 0, 0); cw * ch], cw, ch);
            dec.decode_into_rgb16(
                png_bytes,
                zenpixels::PixelViewMut::from_imgref_mut(
                    small16.as_mut(),
                    zenpixels::ColorSpace::untagged(3, zenpixels::AlphaMode::None),
                )
                .unwrap(),
            )
            .unwrap();
            for y in 0..ch {
                for x in 0..cw {
                    assert_eq!(
                        small16[(x, y)],
                        expected_rgb16[y * w + x],
                        "{label}/{tname} clipped rgb16 ({x},{y})"
                    );
                }
            }
        }
    }
}

#[test]
fn decode_into_parity_all_color_types_and_bit_depths() {
    let (w, h) = (37usize, 23usize);

    // 1. RGB8 (compressed + stored)
    let rgb8_rows: Vec<Vec<u8>> = (0..h)
        .map(|y| {
            (0..w * 3)
                .map(|x| ((x * 13 + y * 29) & 0xFF) as u8)
                .collect()
        })
        .collect();
    let rgb8_f = filter_rows_rotating(&rgb8_rows, 3);
    assert_all_decode_into_targets_match(
        "rgb8-compressed",
        &build_png(w as u32, h as u32, 8, 2, None, None, None, &rgb8_f, false),
    );
    assert_all_decode_into_targets_match(
        "rgb8-stored",
        &build_png(w as u32, h as u32, 8, 2, None, None, None, &rgb8_f, true),
    );

    // 2. RGB8 + tRNS
    let trns_rgb = [0u8, rgb8_rows[0][0], 0, rgb8_rows[0][1], 0, rgb8_rows[0][2]];
    assert_all_decode_into_targets_match(
        "rgb8-trns",
        &build_png(
            w as u32,
            h as u32,
            8,
            2,
            None,
            Some(&trns_rgb),
            None,
            &rgb8_f,
            false,
        ),
    );

    // 3. RGBA8 (with alpha = 0, 128, 255)
    let rgba8_rows: Vec<Vec<u8>> = (0..h)
        .map(|y| {
            (0..w)
                .flat_map(|x| {
                    let a = match (x + y) % 3 {
                        0 => 0,
                        1 => 128,
                        _ => 255,
                    };
                    [
                        ((x * 7 + y) & 0xFF) as u8,
                        ((x + y * 11) & 0xFF) as u8,
                        ((x ^ (y * 5)) & 0xFF) as u8,
                        a,
                    ]
                })
                .collect()
        })
        .collect();
    let rgba8_f = filter_rows_rotating(&rgba8_rows, 4);
    assert_all_decode_into_targets_match(
        "rgba8",
        &build_png(w as u32, h as u32, 8, 6, None, None, None, &rgba8_f, false),
    );

    // 4. Gray8, Gray8+tRNS, GrayAlpha8
    let gray8_rows: Vec<Vec<u8>> = (0..h)
        .map(|y| (0..w).map(|x| ((x * 17 + y * 31) & 0xFF) as u8).collect())
        .collect();
    let gray8_f = filter_rows_rotating(&gray8_rows, 1);
    assert_all_decode_into_targets_match(
        "gray8",
        &build_png(w as u32, h as u32, 8, 0, None, None, None, &gray8_f, false),
    );
    assert_all_decode_into_targets_match(
        "gray8-trns",
        &build_png(
            w as u32,
            h as u32,
            8,
            0,
            None,
            Some(&[0, gray8_rows[0][0]]),
            None,
            &gray8_f,
            false,
        ),
    );

    let ga8_rows: Vec<Vec<u8>> = (0..h)
        .map(|y| {
            (0..w)
                .flat_map(|x| {
                    [
                        ((x * 9 + y * 5) & 0xFF) as u8,
                        ((x * 23 + y * 7) & 0xFF) as u8,
                    ]
                })
                .collect()
        })
        .collect();
    let ga8_f = filter_rows_rotating(&ga8_rows, 2);
    assert_all_decode_into_targets_match(
        "gray-alpha8",
        &build_png(w as u32, h as u32, 8, 4, None, None, None, &ga8_f, false),
    );

    // 5. Sub-byte Gray 1/2/4-bit (with and without tRNS)
    for bd in [1u8, 2, 4] {
        let row_bytes = (w * bd as usize).div_ceil(8);
        let rows: Vec<Vec<u8>> = (0..h)
            .map(|y| {
                (0..row_bytes)
                    .map(|x| ((x * 53 + y * 97) & 0xFF) as u8)
                    .collect()
            })
            .collect();
        let f = filter_rows_rotating(&rows, 1);
        assert_all_decode_into_targets_match(
            &format!("gray{bd}"),
            &build_png(w as u32, h as u32, bd, 0, None, None, None, &f, false),
        );
        assert_all_decode_into_targets_match(
            &format!("gray{bd}-trns"),
            &build_png(
                w as u32,
                h as u32,
                bd,
                0,
                None,
                Some(&[0, 1]),
                None,
                &f,
                false,
            ),
        );
    }

    // 6. Palette 1/2/4/8-bit (with and without tRNS)
    let mut plte = Vec::with_capacity(256 * 3);
    let mut plte_trns = Vec::with_capacity(256);
    for i in 0..256u16 {
        plte.push((i.wrapping_mul(37)) as u8);
        plte.push((255 - i) as u8);
        plte.push(((i * 73) ^ 0x55) as u8);
        plte_trns.push((i * 19) as u8);
    }
    for bd in [1u8, 2, 4, 8] {
        let max_entries = 1usize << bd;
        let row_bytes = (w * bd as usize).div_ceil(8);
        let rows: Vec<Vec<u8>> = (0..h)
            .map(|y| {
                (0..row_bytes)
                    .map(|x| ((x * 41 + y * 67) & 0xFF) as u8)
                    .collect()
            })
            .collect();
        let f = filter_rows_rotating(&rows, 1);
        let p = &plte[..max_entries * 3];
        let t = &plte_trns[..max_entries.min(32)];
        assert_all_decode_into_targets_match(
            &format!("pal{bd}"),
            &build_png(w as u32, h as u32, bd, 3, Some(p), None, None, &f, false),
        );
        assert_all_decode_into_targets_match(
            &format!("pal{bd}-trns"),
            &build_png(w as u32, h as u32, bd, 3, Some(p), Some(t), None, &f, false),
        );
    }

    // 7. 16-bit formats: Gray16, Gray16+tRNS, GrayAlpha16, RGB16, RGB16+tRNS, RGBA16
    for (name, ct, channels, trns) in [
        ("gray16", 0u8, 1usize, None),
        ("gray16-trns", 0, 1, Some(&[0x12u8, 0x34][..])),
        ("ga16", 4, 2, None),
        ("rgb16", 2, 3, None),
        (
            "rgb16-trns",
            2,
            3,
            Some(&[0x12u8, 0x34, 0x56, 0x78, 0x9A, 0xBC][..]),
        ),
        ("rgba16", 6, 4, None),
    ] {
        let bpp = channels * 2;
        let rows: Vec<Vec<u8>> = (0..h)
            .map(|y| {
                (0..w * bpp)
                    .map(|x| ((x * 19 + y * 43 + 7) & 0xFF) as u8)
                    .collect()
            })
            .collect();
        let f = filter_rows_rotating(&rows, bpp);
        assert_all_decode_into_targets_match(
            name,
            &build_png(w as u32, h as u32, 16, ct, None, trns, None, &f, false),
        );
    }

    // 8. Non-sRGB SDR cICP (Display-P3, BT.709, Linear sRGB, BT.2020 SDR)
    for (name, cicp) in [
        ("rgb8-cicp-p3", [12u8, 13, 0, 1]),
        ("rgb8-cicp-bt709", [1, 1, 0, 1]),
        ("rgb8-cicp-linear", [1, 8, 0, 1]),
        ("rgb8-cicp-bt2020-sdr", [9, 13, 0, 1]),
    ] {
        assert_decode_into_targets(
            name,
            &build_png(
                w as u32,
                h as u32,
                8,
                2,
                None,
                None,
                Some(cicp),
                &rgb8_f,
                false,
            ),
            false,
        );
    }

    // 8b. HDR PQ BT.2020 16-bit native path (`decode_into_rgb16` preserves native u16 values)
    {
        let rgb16_rows: Vec<Vec<u8>> = (0..h)
            .map(|y| {
                (0..w * 6)
                    .map(|x| ((x * 23 + y * 51) & 0xFF) as u8)
                    .collect()
            })
            .collect();
        let rgb16_f = filter_rows_rotating(&rgb16_rows, 6);
        let pq16_png = build_png(
            w as u32,
            h as u32,
            16,
            2,
            None,
            None,
            Some([9, 16, 0, 1]),
            &rgb16_f,
            false,
        );
        let expected = ref_rgb16(
            PngDecoderConfig::new()
                .decode(&pq16_png)
                .unwrap()
                .into_buffer(),
        );
        for policy in [ThreadingPolicy::Sequential, ThreadingPolicy::Parallel] {
            let dec = PngDecoderConfig::new().with_threading(policy);
            let mut dst = ImgVec::new(vec![Rgb::new(0u16, 0, 0); w * h], w, h);
            dec.decode_into_rgb16(
                &pq16_png,
                zenpixels::PixelViewMut::from_imgref_mut(
                    dst.as_mut(),
                    zenpixels::PixelFormat::RGB16_BT2100_PQ.color().clone(),
                )
                .unwrap(),
            )
            .unwrap();
            assert_eq!(dst.buf(), expected.as_slice(), "pq16-rgb16 ({policy:?})");
        }
    }

    // 9. Adam7 interlaced PNG (genuine 7-pass Adam7 layout + fixture)
    {
        const PASSES: [(usize, usize, usize, usize); 7] = [
            (0, 0, 8, 8),
            (4, 0, 8, 8),
            (0, 4, 4, 8),
            (2, 0, 4, 4),
            (0, 2, 2, 4),
            (1, 0, 2, 2),
            (0, 1, 1, 2),
        ];
        let mut raw_adam7 = Vec::new();
        for &(x_off, y_off, x_step, y_step) in &PASSES {
            let mut pass_rows = Vec::new();
            let mut y = y_off;
            while y < h {
                let mut row = Vec::new();
                let mut x = x_off;
                while x < w {
                    row.extend_from_slice(&rgba8_rows[y][x * 4..(x + 1) * 4]);
                    x += x_step;
                }
                if !row.is_empty() {
                    pass_rows.push(row);
                }
                y += y_step;
            }
            if !pass_rows.is_empty() {
                raw_adam7.extend_from_slice(&filter_rows_rotating(&pass_rows, 4));
            }
        }
        let mut adam7 = build_png(
            w as u32, h as u32, 8, 6, None, None, None, &raw_adam7, false,
        );
        // Set interlace byte (IHDR offset: 8 sig + 4 len + 4 tag + 12 = byte 28) and recompute IHDR CRC.
        adam7[28] = 1;
        let ihdr_crc = zenflate::crc32(0, &adam7[12..29]);
        adam7[29..33].copy_from_slice(&ihdr_crc.to_be_bytes());
        assert_all_decode_into_targets_match("adam7-rgba8", &adam7);
        let mut linear = adam7[..33].to_vec();
        write_chunk(&mut linear, b"cICP", &[1, 8, 0, 1]);
        linear.extend_from_slice(&adam7[33..]);
        assert_decode_into_targets("adam7-linear", &linear, false);

        let fixture = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/idot/interlaced_with_idot.png"
        ))
        .unwrap();
        assert_all_decode_into_targets_match("adam7-fixture", &fixture);
    }
}

#[test]
fn decode_into_odd_widths_and_all_filters() {
    let widths = [1usize, 2, 3, 5, 7, 15, 16, 17, 19, 31, 33, 63, 65];
    let h = 11usize;
    for &w in &widths {
        for (ct, bpp) in [(2u8, 3usize), (6, 4), (0, 1)] {
            let rows: Vec<Vec<u8>> = (0..h)
                .map(|y| {
                    (0..w * bpp)
                        .map(|x| ((x.wrapping_mul(37) ^ y.wrapping_mul(91)).wrapping_add(13)) as u8)
                        .collect()
                })
                .collect();
            let f = filter_rows_rotating(&rows, bpp);
            let png = build_png(w as u32, h as u32, 8, ct, None, None, None, &f, false);
            assert_all_decode_into_targets_match(&format!("w{w}-ct{ct}"), &png);
        }
    }
}

#[test]
fn decode_into_truncated_still_errors_even_when_dst_is_smaller() {
    let (w, h) = (32usize, 32usize);
    let rows: Vec<Vec<u8>> = (0..h)
        .map(|y| (0..w * 3).map(|x| ((x + y) & 0xFF) as u8).collect())
        .collect();
    // Only feed 16 rows instead of 32
    let short_f = filter_rows_rotating(&rows[..16], 3);
    let truncated_png = build_png(w as u32, h as u32, 8, 2, None, None, None, &short_f, false);

    let dec = PngDecoderConfig::new().with_threading(ThreadingPolicy::Sequential);
    let mut small = ImgVec::new(vec![Rgb::new(0u8, 0, 0); 8 * 8], 8, 8);
    assert!(
        dec.decode_into_rgb8(
            &truncated_png,
            zenpixels::PixelViewMut::from_imgref_mut(small.as_mut(), zenpixels::ColorSpace::SRGB)
                .unwrap()
        )
        .is_err(),
        "truncated PNG must still error even when dst_h < img_h"
    );
}

#[test]
fn push_decoder_and_streaming_strided_parity() {
    let (w, h) = (96usize, 64usize);
    let pixels: Vec<Rgb<u8>> = (0..w * h)
        .map(|i| Rgb::new((i * 7) as u8, (i * 13) as u8, (i * 29) as u8))
        .collect();
    let cfg = PngEncoderConfig::default().with_compression(Compression::Fast);
    let png = cfg
        .encode_request()
        .encode(
            zenpixels::PixelView::from_imgref(
                Img::new(pixels.as_slice(), w, h),
                zenpixels::ColorSpace::SRGB,
            )
            .unwrap(),
        )
        .unwrap()
        .into_vec();

    // Custom strided DecodeRowSink with padding
    struct StridedSink {
        buf: Vec<u8>,
        stride: usize,
        w: u32,
        h: u32,
        desc: PixelFormat,
    }
    impl DecodeRowSink for StridedSink {
        fn begin(
            &mut self,
            width: u32,
            height: u32,
            descriptor: PixelFormat,
        ) -> Result<(), SinkError> {
            self.w = width;
            self.h = height;
            self.stride = width as usize * descriptor.layout().bytes_per_pixel() + 19;
            self.desc = descriptor;
            self.buf = vec![0xAAu8; height as usize * self.stride];
            Ok(())
        }
        fn provide_next_buffer(
            &mut self,
            strip: RowStrip,
            descriptor: &PixelFormat,
        ) -> Result<PixelViewMut<'_>, SinkError> {
            let start = strip.y as usize * self.stride;
            let len = (strip.height as usize - 1) * self.stride
                + strip.width as usize * descriptor.layout().bytes_per_pixel();
            PixelViewMut::new(
                &mut self.buf[start..start + len],
                strip.width,
                strip.height,
                self.stride,
                descriptor.clone(),
            )
            .map_err(|e| SinkError::from(format!("{e}")))
        }
        fn finish(&mut self) -> Result<(), SinkError> {
            Ok(())
        }
    }

    let ref_bytes = PngDecoderConfig::new()
        .decode(&png)
        .unwrap()
        .into_buffer()
        .as_view()
        .to_contiguous_bytes()
        .unwrap()
        .into_owned();

    for policy in [ThreadingPolicy::Sequential, ThreadingPolicy::Parallel] {
        let mut sink = StridedSink {
            buf: Vec::new(),
            stride: 0,
            w: 0,
            h: 0,
            desc: PixelFormat::RGB8_SRGB,
        };
        let limits = ResourceLimits::none().with_threading(policy);
        PngDecoderConfig::new()
            .job()
            .with_limits(limits)
            .push_decoder(Cow::Borrowed(&png), &mut sink, &[])
            .unwrap();
        for y in 0..h {
            let row = &sink.buf[y * sink.stride..y * sink.stride + w * 3];
            assert_eq!(row, &ref_bytes[y * w * 3..(y + 1) * w * 3]);
            // Padding bytes untouched
            assert!(
                sink.buf[y * sink.stride + w * 3..(y + 1) * sink.stride]
                    .iter()
                    .all(|&b| b == 0xAA)
            );
        }

        // Streaming decoder parity
        let mut stream = PngDecoderConfig::new()
            .job()
            .with_limits(limits)
            .streaming_decoder(Cow::Borrowed(&png), &[])
            .unwrap();
        let mut got = vec![0u8; w * h * 3];
        while let Some((y, slice)) = stream.next_batch().unwrap() {
            for r in 0..slice.height() {
                let row = slice.row(r);
                let dst_y = (y + r) as usize;
                got[dst_y * w * 3..(dst_y + 1) * w * 3].copy_from_slice(row);
            }
        }
        assert_eq!(got, ref_bytes);
    }
}

#[test]
fn decode_into_idot_fixtures_parity() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/idot");
    let fixtures = [
        "rgb8_n2",
        "rgba8_n2",
        "rgba8_n3_uneven",
        "rgba8_n8",
        "gray8_n2",
        "pal8_trns_n2",
        "rgb16_n2",
        "boundary_row_paeth",
    ];
    #[cfg(feature = "_dev")]
    zenpng::__set_idot_min_bytes(1);
    for name in fixtures {
        let path = format!("{dir}/{name}.png");
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("failed to read {path}: {e}"));
        assert_all_decode_into_targets_match(&format!("idot-{name}"), &bytes);
    }
    #[cfg(feature = "_dev")]
    zenpng::__set_idot_min_bytes(0);
}

#[cfg(feature = "_dev")]
#[test]
fn decode_into_simd_token_permutations_and_forced_2t() {
    let (w, h) = (67usize, 35usize);
    let rows: Vec<Vec<u8>> = (0..h)
        .map(|y| {
            (0..w * 3)
                .map(|x| ((x.wrapping_mul(17) ^ y.wrapping_mul(43)).wrapping_add(5)) as u8)
                .collect()
        })
        .collect();
    let f = filter_rows_rotating(&rows, 3);
    let png = build_png(w as u32, h as u32, 8, 2, None, None, None, &f, false);
    let expected: Vec<Rgb<u8>> = rows
        .iter()
        .flat_map(|r| (0..w).map(move |x| Rgb::new(r[x * 3], r[x * 3 + 1], r[x * 3 + 2])))
        .collect();

    // Force 2t pipeline even on small test image.
    zenpng::__set_pipeline_min_bytes(1);
    let report = archmage::testing::for_each_token_permutation(
        archmage::testing::CompileTimePolicy::Warn,
        |perm| {
            for policy in [ThreadingPolicy::Sequential, ThreadingPolicy::Parallel] {
                let dec = PngDecoderConfig::new().with_threading(policy);
                let mut dst = ImgVec::new(vec![Rgb::new(0u8, 0, 0); w * h], w, h);
                dec.decode_into_rgb8(
                    &png,
                    zenpixels::PixelViewMut::from_imgref_mut(
                        dst.as_mut(),
                        zenpixels::ColorSpace::SRGB,
                    )
                    .unwrap(),
                )
                .unwrap();
                assert_eq!(
                    dst.buf(),
                    expected.as_slice(),
                    "mismatch under {perm} ({policy:?})"
                );
            }
        },
    );
    zenpng::__set_pipeline_min_bytes(0);
    assert!(report.permutations_run >= 1);
}

#[test]
fn gray_float_uses_source_transfer_independently_of_rgb_primaries() {
    let png = build_png(
        1,
        1,
        8,
        0,
        None,
        None,
        Some([9, 13, 0, 1]),
        &[0, 128],
        false,
    );
    let mut out = [-1.0f32];
    let dst = PixelViewMut::from_bytes(
        bytemuck::cast_slice_mut(&mut out),
        1,
        1,
        PixelFormat::GRAYF32_LINEAR,
    )
    .unwrap();
    PngDecoderConfig::new()
        .decode_into_gray_f32(&png, dst)
        .unwrap();
    assert_eq!(out, [srgb_u8_to_linear(128)]);
}
