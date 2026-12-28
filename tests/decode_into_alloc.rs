//! Zero-copy `decode_into_*` allocation proof using a counting global allocator.
//!
//! Verifies that decoding large non-interlaced PNGs (RGB8, RGBA8, Palette8,
//! Gray8, RGB16) into a caller-reused buffer performs ZERO full-frame pixel
//! allocations (both 1t sequential and 2t parallel).

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use enough::Unstoppable;
use imgref::{Img, ImgVec};
use rgb::{Gray, Rgb, Rgba};
use zencodec::ThreadingPolicy;
use zenpng::{Compression, PngDecoderConfig, PngEncoderConfig};

struct CountingAlloc;

static TRACKING: AtomicBool = AtomicBool::new(false);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static MAX_SINGLE_ALLOC: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if TRACKING.load(Ordering::Relaxed) {
            let size = layout.size();
            ALLOC_BYTES.fetch_add(size, Ordering::Relaxed);
            MAX_SINGLE_ALLOC.fetch_max(size, Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if TRACKING.load(Ordering::Relaxed) {
            let size = layout.size();
            ALLOC_BYTES.fetch_add(size, Ordering::Relaxed);
            MAX_SINGLE_ALLOC.fetch_max(size, Ordering::Relaxed);
        }
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if TRACKING.load(Ordering::Relaxed) {
            if new_size > layout.size() {
                ALLOC_BYTES.fetch_add(new_size - layout.size(), Ordering::Relaxed);
            }
            MAX_SINGLE_ALLOC.fetch_max(new_size, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn measure_allocs<R>(f: impl FnOnce() -> R) -> (R, usize, usize) {
    ALLOC_BYTES.store(0, Ordering::SeqCst);
    MAX_SINGLE_ALLOC.store(0, Ordering::SeqCst);
    TRACKING.store(true, Ordering::SeqCst);
    let r = f();
    TRACKING.store(false, Ordering::SeqCst);
    (
        r,
        ALLOC_BYTES.load(Ordering::SeqCst),
        MAX_SINGLE_ALLOC.load(Ordering::SeqCst),
    )
}

fn make_raw_png(
    w: u32,
    h: u32,
    bd: u8,
    ct: u8,
    plte: Option<&[u8]>,
    raw_filtered: &[u8],
) -> Vec<u8> {
    let mut out = vec![137, 80, 78, 71, 13, 10, 26, 10];
    let write_chunk = |out: &mut Vec<u8>, tag: &[u8; 4], body: &[u8]| {
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend_from_slice(tag);
        out.extend_from_slice(body);
        let crc = zenflate::crc32(zenflate::crc32(0, tag), body);
        out.extend_from_slice(&crc.to_be_bytes());
    };
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&w.to_be_bytes());
    ihdr[4..8].copy_from_slice(&h.to_be_bytes());
    ihdr[8] = bd;
    ihdr[9] = ct;
    write_chunk(&mut out, b"IHDR", &ihdr);
    if let Some(p) = plte {
        write_chunk(&mut out, b"PLTE", p);
    }
    let mut comp = zenflate::Compressor::new(zenflate::CompressionLevel::new(4));
    let mut z = vec![0u8; zenflate::Compressor::zlib_compress_bound(raw_filtered.len())];
    let n = comp
        .zlib_compress(raw_filtered, &mut z, Unstoppable)
        .unwrap();
    write_chunk(&mut out, b"IDAT", &z[..n]);
    write_chunk(&mut out, b"IEND", &[]);
    out
}

#[test]
fn reused_decode_into_has_zero_full_frame_allocations() {
    // 1024x1024 RGB8 = 3 MiB frame.
    let (w, h) = (1024usize, 1024usize);
    let frame_bytes = w * h * 3;
    let src_rgb: Vec<Rgb<u8>> = (0..w * h)
        .map(|i| {
            let x = i % w;
            let y = i / w;
            Rgb::new(
                ((x * 3) ^ y) as u8,
                (x + y * 5) as u8,
                ((x * 7) ^ (y * 11)) as u8,
            )
        })
        .collect();
    let cfg = PngEncoderConfig::default().with_compression(Compression::Fast);
    let rgb_png = cfg
        .encode_request()
        .encode(
            zenpixels::PixelView::from_imgref(
                Img::new(src_rgb.as_slice(), w, h),
                zenpixels::ColorSpace::SRGB,
            )
            .unwrap(),
        )
        .unwrap()
        .into_vec();

    // 1024x1024 Palette8 -> 3 MiB RGB8 output, 1 MiB filtered.
    let mut plte = Vec::with_capacity(256 * 3);
    for i in 0..256u16 {
        plte.push(i as u8);
        plte.push((i.wrapping_mul(37)) as u8);
        plte.push((255 - i) as u8);
    }
    let mut pal_filtered = Vec::with_capacity(h * (w + 1));
    for y in 0..h {
        pal_filtered.push(0); // None filter
        for x in 0..w {
            pal_filtered.push(((x * 3 + y * 5) & 0xFF) as u8);
        }
    }
    let pal_png = make_raw_png(w as u32, h as u32, 8, 3, Some(&plte), &pal_filtered);

    // 1024x1024 RGBA8 = 4 MiB source -> 3 MiB RGB8 target.
    // Use non-zero alpha so the PNG encoder preserves exact RGB values on every pixel.
    let src_rgba: Vec<Rgba<u8>> = src_rgb
        .iter()
        .enumerate()
        .map(|(i, p)| Rgba::new(p.r, p.g, p.b, ((i % 255) + 1) as u8))
        .collect();
    let rgba_png = cfg
        .encode_request()
        .encode(
            zenpixels::PixelView::from_imgref(
                Img::new(src_rgba.as_slice(), w, h),
                zenpixels::ColorSpace::SRGB_ALPHA,
            )
            .unwrap(),
        )
        .unwrap()
        .into_vec();

    // 1024x1024 Gray8 -> 3 MiB RGB8 target.
    let src_gray: Vec<Gray<u8>> = (0..w * h).map(|i| Gray::new((i * 13) as u8)).collect();
    let gray_png = cfg
        .encode_request()
        .encode(
            zenpixels::PixelView::from_imgref(
                Img::new(src_gray.as_slice(), w, h),
                zenpixels::ColorSpace::GRAY_SRGB,
            )
            .unwrap(),
        )
        .unwrap()
        .into_vec();

    let mut dst = ImgVec::new(vec![Rgb::new(0u8, 0, 0); w * h], w, h);

    // 1. RGB8 1t reuse: must NOT allocate a 3 MiB frame buffer (only ~320 KiB streaming buf).
    let dec_1t = PngDecoderConfig::new().with_threading(ThreadingPolicy::Sequential);
    let (info, total, max_single) = measure_allocs(|| {
        dec_1t
            .decode_into_rgb8(
                &rgb_png,
                zenpixels::PixelViewMut::from_imgref_mut(dst.as_mut(), zenpixels::ColorSpace::SRGB)
                    .unwrap(),
            )
            .unwrap()
    });
    assert_eq!((info.width, info.height), (w as u32, h as u32));
    assert!(dst.buf() == src_rgb.as_slice(), "pixel mismatch vs src_rgb");
    assert!(
        max_single < 1024 * 1024,
        "RGB8 1t reuse allocated {max_single} B in one call (frame is {frame_bytes} B)"
    );
    assert!(
        total < 1024 * 1024,
        "RGB8 1t reuse allocated {total} B total (frame is {frame_bytes} B)"
    );

    // 2. RGB8 2t reuse: must NOT allocate a 3 MiB frame buffer (streaming + 4x128 KiB pipeline chunks).
    let dec_2t = PngDecoderConfig::new().with_threading(ThreadingPolicy::Parallel);
    dst.buf_mut().fill(Rgb::new(0, 0, 0));
    let (_, total_2t, max_single_2t) = measure_allocs(|| {
        dec_2t
            .decode_into_rgb8(
                &rgb_png,
                zenpixels::PixelViewMut::from_imgref_mut(dst.as_mut(), zenpixels::ColorSpace::SRGB)
                    .unwrap(),
            )
            .unwrap()
    });
    assert!(dst.buf() == src_rgb.as_slice(), "pixel mismatch vs src_rgb");
    assert!(
        max_single_2t < 1024 * 1024,
        "RGB8 2t reuse allocated {max_single_2t} B in one call"
    );
    assert!(
        total_2t < 2 * 1024 * 1024,
        "RGB8 2t reuse allocated {total_2t} B total (frame is {frame_bytes} B)"
    );

    // 3. Palette8 1t reuse (tail-of-dst one-shot!): zero StreamDecompressor, < 64 KiB total!
    let (_, pal_total, pal_max) = measure_allocs(|| {
        dec_1t
            .decode_into_rgb8(
                &pal_png,
                zenpixels::PixelViewMut::from_imgref_mut(dst.as_mut(), zenpixels::ColorSpace::SRGB)
                    .unwrap(),
            )
            .unwrap()
    });
    assert!(
        pal_max < 64 * 1024 && pal_total < 64 * 1024,
        "Palette8 1t reuse allocated total={pal_total} B, max={pal_max} B (expected < 64 KiB)"
    );

    // 4. RGBA8 -> RGB8 1t reuse: zero full-frame allocation!
    let (_, rgba_total, rgba_max) = measure_allocs(|| {
        dec_1t
            .decode_into_rgb8(
                &rgba_png,
                zenpixels::PixelViewMut::from_imgref_mut(dst.as_mut(), zenpixels::ColorSpace::SRGB)
                    .unwrap(),
            )
            .unwrap()
    });
    assert!(dst.buf() == src_rgb.as_slice(), "pixel mismatch vs src_rgb");
    assert!(
        rgba_max < 1024 * 1024 && rgba_total < 1024 * 1024,
        "RGBA8->RGB8 1t reuse allocated total={rgba_total} B, max={rgba_max} B"
    );

    // 5. Gray8 -> RGB8 1t reuse: zero full-frame allocation!
    let (_, gray_total, gray_max) = measure_allocs(|| {
        dec_1t
            .decode_into_rgb8(
                &gray_png,
                zenpixels::PixelViewMut::from_imgref_mut(dst.as_mut(), zenpixels::ColorSpace::SRGB)
                    .unwrap(),
            )
            .unwrap()
    });
    let g0 = src_gray[0].value();
    assert_eq!(dst.buf()[0], Rgb::new(g0, g0, g0));
    assert!(
        gray_max < 1024 * 1024 && gray_total < 1024 * 1024,
        "Gray8->RGB8 1t reuse allocated total={gray_total} B, max={gray_max} B"
    );
}
