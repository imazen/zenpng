//! Apple ImageIO's iDOT path mis-decodes 1/2/4-bit grayscale (its serial
//! path is fine; measured on macOS 27, `tests/fixtures/idot/mac/`), so the
//! encoder never segments those. Separate test binary: it lowers the
//! process-wide iDOT size threshold so a small image qualifies.

#![cfg(all(feature = "_dev", not(target_arch = "wasm32")))]

use imgref::ImgVec;
use rgb::Rgba;
use zenpng::{DowncastFlags, IndexedBitDepth, IndexedImage, PaletteRef, PngEncoderConfig};

fn has_idot(png: &[u8]) -> bool {
    png.windows(4).any(|w| w == b"iDOT")
}

fn encode_levels(levels: u32) -> Vec<u8> {
    let (w, h) = (256usize, 256usize);
    let step = 255 / (levels - 1);
    let px: Vec<Rgba<u8>> = (0..w * h)
        .map(|i| {
            let v = (((i * 7 + i / w) as u32 % levels) * step) as u8;
            Rgba {
                r: v,
                g: v,
                b: v,
                a: 255,
            }
        })
        .collect();
    let mut flags = DowncastFlags::default();
    flags.indexed = false; // force the grayscale (not palette) encoding
    let cfg = PngEncoderConfig::default()
        .with_downcast(flags)
        .with_decode_segments(4);
    cfg.encode_request()
        .encode(
            zenpixels::PixelView::from_imgref(
                ImgVec::new(px, w, h).as_ref(),
                zenpixels::ColorSpace::SRGB_ALPHA,
            )
            .unwrap(),
        )
        .unwrap()
        .into_vec()
}

#[test]
fn sub_byte_gray_and_indexed_are_never_segmented() {
    zenpng::__set_idot_min_bytes(1);
    for (levels, depth) in [(2u32, 1u8), (4, 2), (16, 4)] {
        let png = encode_levels(levels);
        assert_eq!(
            (png[24], png[25]),
            (depth, 0),
            "{levels} levels: expected {depth}-bit gray"
        );
        assert!(!has_idot(&png), "{depth}-bit gray got an iDOT");
    }
    // 1/2/4-bit pre-indexed PNGs must also never emit iDOT even with decode_segments > 1.
    let cfg = PngEncoderConfig::default().with_decode_segments(4);
    for (bit_depth, depth_num, colors) in [
        (IndexedBitDepth::Bit1, 1u8, 2usize),
        (IndexedBitDepth::Bit2, 2u8, 4usize),
        (IndexedBitDepth::Bit4, 4u8, 16usize),
    ] {
        let palette: Vec<[u8; 3]> = (0..colors)
            .map(|i| [(i * 15) as u8, (i * 7) as u8, 255 - (i * 11) as u8])
            .collect();
        let indices: Vec<u8> = (0..256 * 256).map(|i| (i % colors) as u8).collect();
        let img = IndexedImage::new(256, 256, &indices, PaletteRef::new(&palette).unwrap())
            .unwrap()
            .with_bit_depth(bit_depth)
            .unwrap();
        let png = cfg.encode_request().encode_indexed(&img).unwrap();
        assert_eq!((png.data()[24], png.data()[25]), (depth_num, 3));
        assert!(
            !has_idot(png.data()),
            "{depth_num}-bit indexed PNG must not emit iDOT"
        );
    }
    // 8-bit gray is still segmented.
    let png = encode_levels(256);
    assert_eq!((png[24], png[25]), (8, 0));
    assert!(has_idot(&png), "8-bit gray should be segmented");
}
