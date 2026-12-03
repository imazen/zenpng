//! `push_decoder` (the zencodec row-sink path) and the streaming decoder must reject a short IDAT
//! stream exactly like `decode()` does, for both its passthrough (RGB8/RGBA8)
//! and expander (every other format) branches. A partial image delivered to
//! the sink without an error would hand callers uninitialised rows.

use enough::Unstoppable;
use zencodec::decode::{DecodeJob, DecodeRowSink, DecoderConfig, SinkError, StreamingDecode};
use zenpixels::{PixelFormat, PixelViewMut};
use zenpng::{PngDecodeConfig, PngDecoderConfig, decode};

struct CollectSink(Vec<u8>);

impl DecodeRowSink for CollectSink {
    fn provide_next_buffer(
        &mut self,
        strip: zencodec::decode::RowStrip,
        descriptor: &PixelFormat,
    ) -> Result<PixelViewMut<'_>, SinkError> {
        let stride = strip.width as usize * descriptor.layout().bytes_per_pixel();
        self.0.resize(strip.height as usize * stride, 0);
        Ok(PixelViewMut::new_with_format_cow(
            &mut self.0,
            strip.width,
            strip.height,
            stride,
            zenpixels::FormatCow::from_owned(descriptor.clone()),
        )
        .expect("sized"))
    }
}

/// A valid `w`×`rows` PNG whose IHDR then claims `2 * rows` rows: every chunk
/// and the zlib stream are intact, the image data just ends early.
fn short_png(color: png::ColorType, channels: usize, w: u32, rows: u32) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, rows);
        enc.set_color(color);
        enc.set_depth(png::BitDepth::Eight);
        let mut wr = enc.write_header().unwrap();
        let data: Vec<u8> = (0..w as usize * rows as usize * channels)
            .map(|i| (i * 31 % 251) as u8)
            .collect();
        wr.write_image_data(&data).unwrap();
    }
    // IHDR data starts at byte 16: width(4) height(4). Height at 20..24.
    out[20..24].copy_from_slice(&(2 * rows).to_be_bytes());
    let crc = crc32(&out[12..29]);
    out[29..33].copy_from_slice(&crc.to_be_bytes());
    out
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in bytes {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
        }
    }
    !c
}

#[test]
fn push_decoder_rejects_short_image_data_like_decode() {
    for (name, color, channels) in [
        ("rgb8 (passthrough)", png::ColorType::Rgb, 3),
        ("gray8 (expander)", png::ColorType::Grayscale, 1),
        ("gray+alpha8 (expander)", png::ColorType::GrayscaleAlpha, 2),
    ] {
        let data = short_png(color, channels, 40, 16);
        let err = decode(&data, &PngDecodeConfig::default(), &Unstoppable)
            .expect_err("decode() accepts the short stream");
        assert!(
            matches!(err.error(), zenpng::PngError::Truncated(_)),
            "{name}: short image data should be Truncated, got {}",
            err.error()
        );
        let mut sink = CollectSink(Vec::new());
        let res =
            PngDecoderConfig::new()
                .job()
                .push_decoder(data.as_slice().into(), &mut sink, &[]);
        assert!(
            res.is_err(),
            "{name}: push_decoder accepted the short stream"
        );

        let mut dec = PngDecoderConfig::new()
            .job()
            .streaming_decoder(data.as_slice().into(), &[])
            .unwrap();
        let mut rows = 0;
        let end = loop {
            match dec.next_batch() {
                Ok(Some(_)) => rows += 1,
                Ok(None) => break Ok(rows),
                Err(e) => break Err(e),
            }
        };
        assert!(
            end.is_err(),
            "{name}: streaming decoder ended cleanly after {rows} of 32 rows"
        );
    }
}

/// `push_decoder`, the streaming decoder and `decode()` must produce identical pixels for every
/// color type and bit depth (the 44 tiny fixtures cover all of them,
/// including tRNS, sub-byte gray and palette).
#[test]
fn push_decoder_matches_decode_on_every_format() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/idot");
    let mut checked = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "png") {
            continue;
        }
        let data = std::fs::read(&path).unwrap();
        let Ok(expected) = decode(&data, &PngDecodeConfig::default(), &Unstoppable) else {
            continue; // deliberately broken fixtures
        };
        let mut sink = CollectSink(Vec::new());
        PngDecoderConfig::new()
            .job()
            .push_decoder(data.as_slice().into(), &mut sink, &[])
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let expected = expected
            .pixels
            .as_view()
            .to_contiguous_bytes()
            .unwrap()
            .into_owned();
        assert_eq!(sink.0, expected, "{}", path.display());
        // The streaming decoder returns batches of rows (interlaced files
        // are rejected there).
        if data[28] == 0 {
            let mut dec = PngDecoderConfig::new()
                .job()
                .streaming_decoder(data.as_slice().into(), &[])
                .unwrap();
            let mut got = Vec::new();
            let mut next_y = 0;
            while let Some((y, rows)) = dec.next_batch().unwrap() {
                assert_eq!(y, next_y, "{}: batch start", path.display());
                for r in 0..rows.height() {
                    got.extend_from_slice(rows.row(r));
                }
                next_y += rows.height();
            }
            assert_eq!(got, expected, "{}: streaming", path.display());
        }
        checked += 1;
    }
    assert!(checked >= 30, "only {checked} fixtures decoded");
}

fn chunk(png: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    png.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = png.len();
    png.extend_from_slice(kind);
    png.extend_from_slice(data);
    let crc = crc32(&png[start..]);
    png.extend_from_slice(&crc.to_be_bytes());
}

/// Gray8 64×64 whose zlib stream carries 400 KB of trailing data (so the
/// last row is produced long before the footer) and a corrupt Adler-32.
fn bad_adler_png() -> Vec<u8> {
    let (w, h) = (64usize, 64usize);
    let mut raw = Vec::new();
    for y in 0..h {
        raw.push(0u8);
        raw.extend((0..w).map(|x| (x * 3 + y) as u8));
    }
    raw.extend(std::iter::repeat_n(7u8, 400 * 1024));
    let mut c = zenflate::Compressor::new(zenflate::CompressionLevel::new(6));
    let mut z = vec![0u8; zenflate::Compressor::zlib_compress_bound(raw.len())];
    let n = c.zlib_compress(&raw, &mut z, Unstoppable).unwrap();
    z.truncate(n);
    z[n - 1] ^= 1;
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&(w as u32).to_be_bytes());
    ihdr[4..8].copy_from_slice(&(h as u32).to_be_bytes());
    ihdr[8] = 8;
    chunk(&mut png, b"IHDR", &ihdr);
    chunk(&mut png, b"IDAT", &z);
    chunk(&mut png, b"IEND", &[]);
    png
}

#[test]
fn strict_policy_verifies_adler_in_push_and_streaming() {
    use zencodec::decode::DecodePolicy;
    let data = bad_adler_png();
    for strict in [false, true] {
        let policy = DecodePolicy::none().with_strict(strict);
        let mut sink = CollectSink(Vec::new());
        let push = PngDecoderConfig::new()
            .job()
            .try_with_policy(policy)
            .unwrap()
            .push_decoder(data.as_slice().into(), &mut sink, &[]);
        assert_eq!(push.is_err(), strict, "push_decoder, strict={strict}");

        let mut dec = PngDecoderConfig::new()
            .job()
            .try_with_policy(policy)
            .unwrap()
            .streaming_decoder(data.as_slice().into(), &[])
            .unwrap();
        let end = loop {
            match dec.next_batch() {
                Ok(Some(_)) => {}
                Ok(None) => break Ok(()),
                Err(e) => break Err(e),
            }
        };
        assert_eq!(end.is_err(), strict, "streaming, strict={strict}");
    }
}

#[test]
fn push_respects_bounded_loans_and_preserves_color_metadata() {
    use std::num::NonZeroU32;
    use zencodec::decode::{BatchMeta, RowMetadata};
    use zencodec_io::CollectSink as PixelCollector;
    use zenpixels::{Cicp, HdrMetadata};

    #[derive(Default)]
    struct Bounded {
        output: PixelCollector,
        next_y: u32,
    }
    impl DecodeRowSink for Bounded {
        fn begin(&mut self, w: u32, h: u32, spec: PixelFormat) -> Result<(), SinkError> {
            self.output.begin(w, h, spec)
        }

        fn max_buffer_rows(&self) -> NonZeroU32 {
            NonZeroU32::new(2).unwrap()
        }

        fn provide_next_buffer(
            &mut self,
            _strip: zencodec::decode::RowStrip,
            _spec: &PixelFormat,
        ) -> Result<PixelViewMut<'_>, SinkError> {
            Err("the decoder omitted row metadata".into())
        }

        fn provide_buffer_with_metadata(
            &mut self,
            batch: BatchMeta,
            size: zencodec::decode::StripDimensions,
            spec: &PixelFormat,
            metadata: &RowMetadata,
        ) -> Result<PixelViewMut<'_>, SinkError> {
            assert!(batch.is_final);
            assert_eq!(batch.y, self.next_y);
            assert!(size.height > 0 && size.height <= self.max_buffer_rows().get());
            assert_eq!(
                metadata.origin.as_ref().unwrap().cicp(),
                Some(Cicp::BT2100_PQ_RGB)
            );
            assert!(metadata.hdr.content_light_level.is_some());
            self.next_y += size.height;
            self.output
                .provide_buffer_with_metadata(batch, size, spec, metadata)
        }

        fn finish(&mut self) -> Result<(), SinkError> {
            self.output.finish()
        }
    }

    // The large RGBA case crosses the x86_64 pipeline threshold. All cases
    // use Paeth so the first row of each strip depends on the preceding one.
    for (color, w, h) in [
        (png::ColorType::Rgb, 5, 7),
        (png::ColorType::Rgba, 4096, 800),
        (png::ColorType::Grayscale, 5, 7),
    ] {
        let channels = color.samples();
        let expected: Vec<u8> = (0..w as usize * h as usize * channels)
            .map(|i| (i.wrapping_mul(29) ^ (i >> 15)) as u8)
            .collect();
        let mut file = Vec::new();
        {
            let mut writer = png::Encoder::new(&mut file, w, h);
            writer.set_color(color);
            writer.set_filter(png::Filter::Paeth);
            writer
                .write_header()
                .unwrap()
                .write_image_data(&expected)
                .unwrap();
        }
        let mut tags = Vec::new();
        chunk(&mut tags, b"cICP", &[9, 16, 0, 1]);
        chunk(
            &mut tags,
            b"cLLI",
            &[0, 0x98, 0x96, 0x80, 0, 0x0f, 0x42, 0x40],
        );
        file.splice(33..33, tags);
        let mut sink = Bounded::default();
        let output = PngDecoderConfig::new()
            .job()
            .push_decoder(file.as_slice().into(), &mut sink, &[])
            .unwrap();
        assert_eq!((output.width, output.height), (w, h));
        assert_eq!(sink.next_y, h);
        let mut pull = PngDecoderConfig::new()
            .job()
            .streaming_decoder(file.as_slice().into(), &[])
            .unwrap();
        let (_, first) = pull.next_batch().unwrap().unwrap();
        let pixels = sink.output.into_buffer().unwrap();
        assert_eq!(pixels.format(), &output.native_format);
        assert_eq!(
            pixels.as_view().to_contiguous_bytes().unwrap().as_ref(),
            expected
        );
        assert_eq!(first.origin(), Some(pixels.origin()));
        assert_eq!(first.hdr(), pixels.hdr());
        assert_ne!(first.hdr(), HdrMetadata::default());

        if color == png::ColorType::Rgb {
            let mut converted = Bounded::default();
            let output = PngDecoderConfig::new()
                .job()
                .push_decoder(
                    file.as_slice().into(),
                    &mut converted,
                    &[PixelFormat::RGBA8_SRGB],
                )
                .unwrap();
            let pixels = converted.output.into_buffer().unwrap();
            assert_eq!(output.native_format, *pixels.format());
            assert_eq!(pixels.format().layout(), PixelFormat::RGBA8_SRGB.layout());
            assert_eq!(
                pixels.format().color().alpha(),
                zenpixels::AlphaMode::Opaque
            );
            assert!(output.has_alpha);
            let rgba: Vec<_> = expected
                .as_chunks::<3>()
                .0
                .iter()
                .flat_map(|&[r, g, b]| [r, g, b, 255])
                .collect();
            assert_eq!(
                pixels.as_view().to_contiguous_bytes().unwrap().as_ref(),
                rgba
            );
        }
    }
}
