//! Preserve PNG's full cLLI range through the native API and check it independently.
use imgref::ImgRef;
use zenpng::{ApngFrameInput, Compression, PngDecoderConfig, PngEncoderConfig};

#[test]
fn exact_content_light_static_and_animation() {
    let pixels = [rgb::Rgb::new(7u8, 19, 43); 4];
    let rgba = [7u8, 19, 43, 255].repeat(4);
    for raw in [
        [0, 0],
        [1, 1],
        [10_000_000, 2_500_000],
        [u32::MAX, 655_350_001],
    ] {
        let config = PngEncoderConfig::default()
            .with_compression(Compression::None)
            .with_png_metadata(
                zenpng::PngMetadata::new()
                    .with_content_light_level(Some(zenpixels::hdr::ContentLightLevel::new(42, 7)))
                    .with_content_light_level_raw(Some(raw)),
            );
        let still = config
            .encode_request()
            .encode(
                zenpixels::PixelView::from_imgref(
                    ImgRef::new(&pixels, 2, 2),
                    zenpixels::ColorSpace::untagged(3, zenpixels::AlphaMode::None),
                )
                .unwrap(),
            )
            .unwrap()
            .into_vec();
        let anim = config
            .encode_request()
            .encode_apng(
                &[
                    ApngFrameInput::new(
                        zenpixels::PixelView::from_bytes(
                            &rgba,
                            2,
                            2,
                            zenpixels::PixelFormat::new(
                                zenpixels::SampleLayout::RGBA8,
                                zenpixels::ColorSpace::untagged(4, zenpixels::AlphaMode::Straight),
                            )
                            .unwrap(),
                        )
                        .unwrap(),
                        1,
                        10,
                    ),
                    ApngFrameInput::new(
                        zenpixels::PixelView::from_bytes(
                            &rgba,
                            2,
                            2,
                            zenpixels::PixelFormat::new(
                                zenpixels::SampleLayout::RGBA8,
                                zenpixels::ColorSpace::untagged(4, zenpixels::AlphaMode::Straight),
                            )
                            .unwrap(),
                        )
                        .unwrap(),
                        2,
                        10,
                    ),
                ],
                0,
            )
            .unwrap()
            .into_vec();
        for bytes in [&still, &anim] {
            let info = zenpng::probe(bytes).unwrap();
            assert_eq!(info.content_light_level_raw, Some(raw));
            let decoded = PngDecoderConfig::strict()
                .decode_request()
                .decode(bytes)
                .unwrap();
            assert_eq!(decoded.info.content_light_level_raw, Some(raw));
            let decoded = PngDecoderConfig::strict()
                .decode_request()
                .decode_apng(bytes)
                .unwrap();
            assert_eq!(decoded.info.content_light_level_raw, Some(raw));
            let mut oracle = png::Decoder::new(std::io::Cursor::new(bytes))
                .read_info()
                .unwrap();
            let got = oracle.info().content_light_level.as_ref().unwrap();
            assert_eq!(
                [
                    got.max_content_light_level,
                    got.max_frame_average_light_level
                ],
                raw
            );
            let mut out = vec![0; oracle.output_buffer_size().unwrap()];
            oracle.next_frame(&mut out).unwrap();
        }
        let expected = zenpixels::hdr::ContentLightLevel::new(
            (raw[0] / 10_000).min(65535) as u16,
            (raw[1] / 10_000).min(65535) as u16,
        );
        assert_eq!(
            zenpng::probe(&still).unwrap().content_light_level,
            Some(expected)
        );
        // Existing setter explicitly returns to whole-nit input.
        let reset = PngEncoderConfig::default()
            .with_compression(Compression::None)
            .with_png_metadata(
                zenpng::PngMetadata::new()
                    .with_content_light_level(Some(zenpixels::hdr::ContentLightLevel::new(42, 7)))
                    .with_content_light_level_raw(Some(raw))
                    .with_content_light_level(Some(zenpixels::hdr::ContentLightLevel::new(
                        1000, 250,
                    ))),
            );
        let bytes = reset
            .encode_request()
            .encode(
                zenpixels::PixelView::from_imgref(
                    ImgRef::new(&pixels, 2, 2),
                    zenpixels::ColorSpace::untagged(3, zenpixels::AlphaMode::None),
                )
                .unwrap(),
            )
            .unwrap();
        assert_eq!(
            zenpng::probe(bytes.data()).unwrap().content_light_level_raw,
            Some([10_000_000, 2_500_000])
        );
    }
}
