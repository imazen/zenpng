//! Text chunks and PNG metadata chunk validation (independent `png = "0.18"` checks).
use std::io::Cursor;
use zenpng::{PngEncoderConfig, PngMetadata, PngTime};

fn chunks(png: &[u8]) -> Vec<([u8; 4], Vec<u8>)> {
    let mut out = Vec::new();
    let mut pos = 8;
    while pos + 12 <= png.len() {
        let len = u32::from_be_bytes(png[pos..pos + 4].try_into().unwrap()) as usize;
        let ty: [u8; 4] = png[pos + 4..pos + 8].try_into().unwrap();
        out.push((ty, png[pos + 8..pos + 8 + len].to_vec()));
        pos += 12 + len;
    }
    out
}

#[test]
fn latin1_text_is_text_and_wider_text_is_itxt() {
    let pixels = vec![rgb::Rgb { r: 1u8, g: 2, b: 3 }; 4];
    let img = imgref::ImgVec::new(pixels, 2, 2);
    let png_meta = PngMetadata::new()
        .with_text("Title", "Bj\u{f8}rn")
        .with_text("Author", "Sog\u{14d} Gor\u{14d}");
    let config = PngEncoderConfig::default();
    let png = config
        .encode_request()
        .with_png_metadata(&png_meta)
        .encode(
            zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB).unwrap(),
        )
        .unwrap();
    let all = chunks(png.data());
    let text: Vec<_> = all.iter().filter(|(t, _)| t == b"tEXt").collect();
    let itxt: Vec<_> = all.iter().filter(|(t, _)| t == b"iTXt").collect();
    // "Bj\u{f8}rn" in Latin-1: one byte 0xF8, not UTF-8's two.
    assert_eq!(text.len(), 1);
    assert_eq!(text[0].1, b"Title\0Bj\xf8rn");
    // \u{14d} (o macron) is outside Latin-1: an uncompressed iTXt with UTF-8 text.
    assert_eq!(itxt.len(), 1);
    assert_eq!(
        itxt[0].1,
        [
            b"Author\0\0\0\0\0".as_slice(),
            "Sog\u{14d} Gor\u{14d}".as_bytes()
        ]
        .concat()
    );
    // And the file still decodes.
    zenpng::decode(png.data()).unwrap();
}

#[test]
fn compressed_text_emits_valid_ztxt_and_compressed_itxt_for_png_crate() {
    let latin1_val = "Bj\u{f8}rn ".repeat(32);
    let utf8_val = "Sog\u{14d} Gor\u{14d} \u{1F30A} ".repeat(24);
    let png_meta = PngMetadata::new()
        .with_compressed_text("Comment", &latin1_val)
        .with_compressed_text("Description", &utf8_val);
    let encoded = PngEncoderConfig::default()
        .encode_request()
        .with_png_metadata(&png_meta)
        .encode_rgb8(2, 2, &[10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120])
        .unwrap();

    let all = chunks(encoded.data());
    assert_eq!(
        all.iter().filter(|(t, _)| t == b"zTXt").count(),
        1,
        "Latin-1 compressed text must emit zTXt"
    );
    assert_eq!(
        all.iter().filter(|(t, _)| t == b"iTXt").count(),
        1,
        "UTF-8 compressed text must emit compressed iTXt"
    );

    // Independently verify with `png = "0.18"` (decompresses zTXt and compressed iTXt).
    let reader = png::Decoder::new(Cursor::new(encoded.data()))
        .read_info()
        .expect("png 0.18 must parse compressed text chunks");
    let info = reader.info();
    assert_eq!(info.compressed_latin1_text.len(), 1);
    assert_eq!(info.compressed_latin1_text[0].keyword, "Comment");
    assert_eq!(
        info.compressed_latin1_text[0].get_text().unwrap(),
        latin1_val
    );
    assert_eq!(info.utf8_text.len(), 1);
    assert_eq!(info.utf8_text[0].keyword, "Description");
    assert!(info.utf8_text[0].compressed);
    assert_eq!(info.utf8_text[0].get_text().unwrap(), utf8_val);

    // Also roundtrips through zenpng's own decoder.
    let decoded = zenpng::PngDecoderConfig::strict()
        .decode_request()
        .decode(encoded.data())
        .unwrap();
    assert!(
        decoded
            .info
            .text_chunks
            .iter()
            .any(|c| c.keyword == "Comment" && c.text == latin1_val && c.compressed)
    );
}

#[test]
fn metadata_rejects_invalid_keywords_srgb_time_and_xmp() {
    let rgb = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
    let cfg = PngEncoderConfig::default();

    // Invalid PNG §11.3.4.2 keywords: empty, >79 chars, leading/trailing/consecutive spaces, control/non-Latin-1.
    let long_kw = "a".repeat(80);
    for bad_kw in [
        "",
        long_kw.as_str(),
        " Leading",
        "Trailing ",
        "Two  Spaces",
        "Bad\0Nul",
        "Bad\nNewline",
        "Bad\u{007F}Del",
        "Bad\u{00A0}Nbsp",
        "Uni\u{14d}code",
    ] {
        let pm = PngMetadata::new().with_text(bad_kw, "value");
        assert!(
            cfg.encode_request()
                .with_png_metadata(&pm)
                .encode_rgb8(2, 2, &rgb)
                .is_err(),
            "keyword {bad_kw:?} must be rejected"
        );
    }

    // Invalid sRGB rendering intent (> 3).
    let bad_srgb = PngMetadata::new().with_srgb_intent(Some(4));
    assert!(
        cfg.encode_request()
            .with_png_metadata(&bad_srgb)
            .encode_rgb8(2, 2, &rgb)
            .is_err(),
        "srgb_intent 4 must be rejected"
    );

    // Invalid PngTime calendar ranges.
    for bad_time in [
        PngTime {
            year: 2026,
            month: 0,
            day: 1,
            hour: 0,
            minute: 0,
            second: 0,
        },
        PngTime {
            year: 2026,
            month: 13,
            day: 1,
            hour: 0,
            minute: 0,
            second: 0,
        },
        PngTime {
            year: 2026,
            month: 1,
            day: 0,
            hour: 0,
            minute: 0,
            second: 0,
        },
        PngTime {
            year: 2026,
            month: 1,
            day: 32,
            hour: 0,
            minute: 0,
            second: 0,
        },
        PngTime {
            year: 2026,
            month: 1,
            day: 1,
            hour: 24,
            minute: 0,
            second: 0,
        },
        PngTime {
            year: 2026,
            month: 1,
            day: 1,
            hour: 0,
            minute: 60,
            second: 0,
        },
        PngTime {
            year: 2026,
            month: 1,
            day: 1,
            hour: 0,
            minute: 0,
            second: 61,
        },
    ] {
        let pm = PngMetadata::new().with_last_modified(bad_time);
        assert!(
            cfg.encode_request()
                .with_png_metadata(&pm)
                .encode_rgb8(2, 2, &rgb)
                .is_err(),
            "invalid PngTime {bad_time:?} must be rejected"
        );
    }

    // Invalid XMP: non-UTF-8 and NUL-containing XMP must error rather than drop silently.
    for bad_xmp in [&b"\xFF\xFEnot utf8"[..], &b"<xmp>bad\0nul</xmp>"[..]] {
        let meta = zencodec::Metadata::none().with_xmp(bad_xmp);
        assert!(
            cfg.encode_request()
                .with_metadata(&meta)
                .encode_rgb8(2, 2, &rgb)
                .is_err(),
            "invalid XMP {bad_xmp:?} must be rejected"
        );
    }
}
