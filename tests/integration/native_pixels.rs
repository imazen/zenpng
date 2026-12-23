use core::error::Error;
use zenpixels::{PixelFormat, PixelView};
use zenpng::*;

#[test]
fn sink_traces_survive_both_codec_boundaries() {
    use zencodec::decode::{AnimationFrameDecoder, DecodeJob};
    for wrap in [
        PngDecodeJob::wrap_sink_error,
        PngAnimationFrameDecoder::wrap_sink_error,
    ] {
        let original = PixelView::from_bytes(&[], 1, 1, PixelFormat::RGBA8_SRGB)
            .unwrap_err()
            .at()
            .at_str("sink allocation");
        let locations: Vec<_> = original.frames().map(|f| f.location()).collect();
        let err = wrap(Box::new(original));
        assert!(
            err.frames()
                .map(|f| f.location())
                .take(locations.len())
                .eq(locations)
        );
        assert!(
            err.frames()
                .last()
                .unwrap()
                .location()
                .unwrap()
                .file()
                .ends_with("codec.rs")
        );
        assert!(err.full_trace().to_string().contains("sink allocation"));
        assert!(
            err.source()
                .unwrap()
                .source()
                .unwrap()
                .is::<zenpixels::BufferError>()
        );
        let err = wrap(Box::new(std::io::Error::other("closed")));
        assert!(err.frame_count() > 0);
        assert!(
            err.source()
                .unwrap()
                .source()
                .unwrap()
                .is::<std::io::Error>()
        );
    }
}

#[cfg(feature = "quantize")]
#[test]
fn quantizer_traces_survive_all_palette_routes() {
    use enough::Unstoppable as Stop;
    let pixels: Vec<_> = (0..257u16)
        .map(|i| rgb::Rgba::new(i as u8, (i >> 8) as u8, 0, 255))
        .collect();
    let view =
        PixelView::from_pixels_with_color(&pixels, 257, 1, zenpixels::ColorSpace::SRGB_ALPHA)
            .unwrap();
    let q = ZenquantQuantizer::new().with_max_colors(1);
    let cfg = ApngEncodeConfig::default();
    let frames = [ApngFrameInput::new(view.reborrow(), 1, 10)];
    let params = ApngEncodeParams {
        frames: &frames,
        config: &cfg,
        quantizer: &q,
        metadata: None,
        cancel: &Stop,
        deadline: &Stop,
    };
    let gate = QualityGate::MaxDeltaE(0.01);
    for err in [
        encode_indexed(view.reborrow(), &cfg.encode, &q, None, &Stop, &Stop).unwrap_err(),
        encode_auto(view.reborrow(), &cfg.encode, &q, gate, None, &Stop, &Stop).unwrap_err(),
        encode_apng_indexed(&params).unwrap_err(),
        encode_apng_auto(&params, gate).unwrap_err(),
    ] {
        assert!(matches!(
            err.error(),
            PngError::Quantize(zenquant::QuantizeError::InvalidMaxColors(1))
        ));
        assert_eq!(err.crate_info().unwrap().name(), "zenquant");
        assert!(
            err.frames()
                .last()
                .unwrap()
                .location()
                .unwrap()
                .file()
                .ends_with("indexed.rs")
        );
        use zencodec::decode::DecodeJob;
        let err = PngDecodeJob::wrap_sink_error(Box::new(err));
        assert_eq!(err.crate_info().unwrap().name(), "zenquant");
        let err = zencodec::CodecError::of(err);
        assert_eq!(err.crate_info().unwrap().name(), "zenquant");
        let files: Vec<_> = err
            .frames()
            .filter_map(|f| f.location())
            .map(|loc| loc.file())
            .collect();
        assert!(files[0].ends_with("lib.rs"), "{files:?}");
        assert!(files[files.len() - 3].ends_with("quantize.rs"), "{files:?}");
        assert!(files[files.len() - 2].ends_with("indexed.rs"), "{files:?}");
        assert!(files.last().unwrap().ends_with("codec.rs"), "{files:?}");
    }
}

use enough::Unstoppable;
use zenpixels::{AlphaMode, ColorSpace, Primaries, SampleLayout, SignalRange, Transfer};

fn lossless() -> EncodeConfig {
    EncodeConfig::default()
        .with_downcast(DowncastFlags::none())
        .with_compression(Compression::None)
}

#[test]
fn native_still_and_animation_keep_strided_color_and_samples() {
    use zencodec::decode::{AnimationFrameDecoder, DecodeJob, DecoderConfig};
    use zenpixels_convert::icc_profiles::DISPLAY_P3_V4;
    let p3 = zenpixels::CustomPrimaries::new(
        (0.673, 0.315),
        (0.251, 0.691),
        (0.147, 0.061),
        (0.3127, 0.329),
    )
    .unwrap();
    let icc = ColorSpace::from_icc(
        DISPLAY_P3_V4.into(),
        AlphaMode::Straight,
        Default::default(),
    )
    .unwrap();
    let legacy = PixelFormat::RGBA8_SRGB.with_custom_primaries(p3).unwrap();
    let gamma = zenpixels::Gamma::from_encoding_gamma(0.45455).unwrap();
    let narrow = ColorSpace::rgb(
        Primaries::Bt709,
        Transfer::Srgb,
        SignalRange::Narrow,
        AlphaMode::Straight,
        None,
    );
    let bytes = [10, 40, 80, 142, 0xee, 0xee, 0xee, 0xee, 55, 83, 119, 223];
    for (format, intent) in [
        (PixelFormat::RGBA8_SRGB, Some(2)),
        (PixelFormat::RGBA8_DISPLAY_P3, None),
        (PixelFormat::new(SampleLayout::RGBA8, narrow).unwrap(), None),
        (PixelFormat::new(SampleLayout::RGBA8, icc).unwrap(), None),
        (
            legacy
                .clone()
                .with_transfer(Transfer::Gamma(gamma))
                .unwrap(),
            None,
        ),
        (legacy, None),
    ] {
        let view = PixelView::new(&bytes, 1, 2, 8, &format).unwrap();
        let cfg = ApngEncodeConfig::default().with_encode(lossless().with_srgb_intent(intent));
        let frames = [
            ApngFrameInput::new(view.reborrow(), 1, 10),
            ApngFrameInput::new(view.reborrow(), 2, 10),
        ];
        let still = encode_rgba8(
            view.reborrow(),
            None,
            &cfg.encode,
            &Unstoppable,
            &Unstoppable,
        )
        .unwrap();
        let animation = encode_apng(&frames, &cfg, None, &Unstoppable, &Unstoppable).unwrap();
        for file in [&still, &animation] {
            let mut oracle = png::Decoder::new(std::io::Cursor::new(file))
                .read_info()
                .unwrap();
            let mut actual = [0; 8];
            oracle.next_frame(&mut actual).unwrap();
            assert_eq!(actual, [10, 40, 80, 142, 55, 83, 119, 223]);
            let wire = oracle.info();
            assert_eq!(wire.srgb.map(|i| i as u8), intent);
            assert_eq!(detect::probe(file).unwrap().srgb_intent, intent);
            if let ColorSpace::Icc { .. } = format.color() {
                assert_eq!(wire.icc_profile.as_deref(), Some(DISPLAY_P3_V4));
            } else if let Some(c) = format.color().to_cicp_lossy().filter(|_| intent.is_none()) {
                let cp = wire.coding_independent_code_points.unwrap();
                assert_eq!(
                    (
                        cp.color_primaries,
                        cp.transfer_function,
                        cp.matrix_coefficients,
                        cp.is_video_full_range_image
                    ),
                    (
                        c.color_primaries,
                        c.transfer_characteristics,
                        0,
                        c.full_range
                    )
                );
            } else if format.color().custom_primaries().is_some() {
                assert_eq!(wire.chrm_chunk.unwrap().red.0.into_scaled(), 67300);
                assert_eq!(
                    wire.gama_chunk.map(|g| g.into_scaled()),
                    matches!(format.transfer(), Some(Transfer::Gamma(_))).then_some(45455)
                );
            }
            let native = decode(file, &PngDecodeConfig::strict(), &Unstoppable).unwrap();
            assert_eq!(native.pixels.format(), &format);
            assert_eq!(native.info.srgb_intent, intent);
            let copied = encode(
                native.pixels.as_view(),
                None,
                &lossless().with_source_color(&native.info),
                &Unstoppable,
                &Unstoppable,
            )
            .unwrap();
            assert_eq!(copied, still);
            let shared = PngDecoderConfig::new().decode(file).unwrap();
            assert_eq!(shared.pixels().format(), &format);
        }
        let decoded = decode_apng(&animation, &PngDecodeConfig::strict(), &Unstoppable).unwrap();
        assert_eq!(decoded.frames.len(), 2);
        let mut adapter = PngDecoderConfig::new()
            .job()
            .animation_frame_decoder(animation.as_slice().into(), &[])
            .unwrap();
        for frame in decoded.frames {
            let shared = adapter.render_next_frame(None).unwrap().unwrap();
            assert_eq!(shared.pixels().format(), &format);
            assert_eq!(frame.pixels.format(), &format);
            for y in 0..2 {
                assert_eq!(shared.pixels().row(y), view.row(y));
                assert_eq!(frame.pixels.row(y), view.row(y));
            }
        }
    }
}

#[test]
fn native_rgba16_animation_preserves_pq_and_byte_order() {
    let samples = [0x1234u16, 0x102, 0xabcd, 0xff00];
    let format = PixelFormat::RGB16_BT2100_PQ
        .with_layout_adapting_alpha(SampleLayout::RGBA16, AlphaMode::Straight)
        .unwrap();
    let view = PixelView::from_bytes(bytemuck::cast_slice(&samples), 1, 1, &format).unwrap();
    let file = encode_apng(
        &[ApngFrameInput::new(view, 1, 3)],
        &ApngEncodeConfig::default(),
        None,
        &Unstoppable,
        &Unstoppable,
    )
    .unwrap();
    let mut oracle = png::Decoder::new(std::io::Cursor::new(&file))
        .read_info()
        .unwrap();
    let mut actual = [0; 8];
    oracle.next_frame(&mut actual).unwrap();
    assert_eq!(actual, [0x12, 0x34, 1, 2, 0xab, 0xcd, 0xff, 0]);
    assert_eq!(
        oracle
            .info()
            .coding_independent_code_points
            .unwrap()
            .transfer_function,
        16
    );
    let decoded = decode_apng(&file, &PngDecodeConfig::strict(), &Unstoppable).unwrap();
    assert_eq!(decoded.frames[0].pixels.format(), &format);
    assert_eq!(
        decoded.frames[0].pixels.row(0),
        bytemuck::cast_slice(&samples)
    );
}

#[cfg(feature = "quantize")]
#[test]
fn palette_routes_preserve_p3_and_report_expanded_channels() {
    let q = ZenquantQuantizer::new();
    let cfg = ApngEncodeConfig::default();
    for alpha in [255, 120] {
        let bytes = [55, 24, 91, alpha, 80, 44, 190, 255];
        let view = PixelView::from_bytes(&bytes, 2, 1, PixelFormat::RGBA8_DISPLAY_P3).unwrap();
        let frames = [ApngFrameInput::new(view.reborrow(), 1, 10)];
        let params = ApngEncodeParams {
            frames: &frames,
            config: &cfg,
            quantizer: &q,
            metadata: None,
            cancel: &Unstoppable,
            deadline: &Unstoppable,
        };
        for data in [
            encode_indexed(
                view.reborrow(),
                &cfg.encode,
                &q,
                None,
                &Unstoppable,
                &Unstoppable,
            )
            .unwrap(),
            encode_auto(
                view.reborrow(),
                &cfg.encode,
                &q,
                QualityGate::MaxDeltaE(1.0),
                None,
                &Unstoppable,
                &Unstoppable,
            )
            .unwrap()
            .data,
            encode_apng_indexed(&params).unwrap(),
            encode_apng_auto(&params, QualityGate::MaxDeltaE(1.0))
                .unwrap()
                .data,
        ] {
            let mut oracle = png::Decoder::new(std::io::Cursor::new(&data));
            oracle.set_transformations(png::Transformations::EXPAND);
            let mut reader = oracle.read_info().unwrap();
            assert_eq!(reader.info().color_type, png::ColorType::Indexed);
            assert_eq!(
                reader
                    .info()
                    .coding_independent_code_points
                    .unwrap()
                    .color_primaries,
                12
            );
            let mut row = [0u8; 8];
            let frame = reader.next_frame(&mut row).unwrap();
            let native = decode(&data, &PngDecodeConfig::strict(), &Unstoppable).unwrap();
            assert_eq!(native.pixels.row(0), &row[..frame.buffer_size()]);
            assert_eq!(
                native.pixels.format().primaries(),
                Some(Primaries::DisplayP3)
            );
            let info = PngDecoderConfig::new().probe(&data).unwrap();
            assert_eq!(
                info.source_color.channel_count,
                Some(if alpha == 255 { 3 } else { 4 })
            );
        }
    }
}

#[test]
fn typed_inputs_reject_reinterpretation() {
    let view = PixelView::from_bytes(&[1, 2, 3, 4], 1, 1, PixelFormat::RGBA8_DISPLAY_P3).unwrap();
    let srgb = PixelView::from_bytes(&[1, 2, 3, 4], 1, 1, PixelFormat::RGBA8_SRGB).unwrap();
    assert!(
        encode_rgb8(
            view.reborrow(),
            None,
            &lossless(),
            &Unstoppable,
            &Unstoppable
        )
        .is_err()
    );
    assert!(
        encode(
            view.reborrow(),
            None,
            &lossless().with_srgb_intent(Some(0)),
            &Unstoppable,
            &Unstoppable
        )
        .is_err()
    );
    assert!(
        encode(
            view.reborrow(),
            None,
            &lossless().with_cicp(Some(zenpixels::Cicp::SRGB)),
            &Unstoppable,
            &Unstoppable
        )
        .is_err()
    );
    let associated = PixelFormat::RGBA8_SRGB
        .with_alpha(AlphaMode::Premultiplied)
        .unwrap();
    assert!(
        encode(
            srgb.reborrow().with_format(&associated).unwrap(),
            None,
            &lossless(),
            &Unstoppable,
            &Unstoppable
        )
        .is_err()
    );
    let frames = [
        ApngFrameInput::new(view, 1, 10),
        ApngFrameInput::new(srgb, 1, 10),
    ];
    assert!(
        encode_apng(
            &frames,
            &ApngEncodeConfig::default(),
            None,
            &Unstoppable,
            &Unstoppable
        )
        .is_err()
    );
}

#[test]
fn invalid_ihdr_retains_probe_trace() {
    let mut png = [0; 33];
    png[..16].copy_from_slice(b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR");
    let err = detect::probe(&png).unwrap_err();
    assert_eq!(err.error(), &detect::ProbeError::Truncated);
    let files: Vec<_> = err
        .frames()
        .filter_map(|f| f.location())
        .map(|loc| loc.file())
        .collect();
    assert!(files.len() >= 2, "{files:?}");
    assert!(files.last().unwrap().ends_with("detect.rs"));
}

#[test]
fn direct_decode_checks_color_before_writing() {
    use zenpixels::PixelViewMut;
    let view = PixelView::from_bytes(&[10, 20, 30], 1, 1, PixelFormat::RGB8_DISPLAY_P3).unwrap();
    let file = encode(view, None, &lossless(), &Unstoppable, &Unstoppable).unwrap();
    let dec = PngDecoderConfig::new();
    let mut dst = [99; 3];
    let target = PixelViewMut::from_bytes(&mut dst, 1, 1, PixelFormat::RGB8_SRGB).unwrap();
    assert!(dec.decode_into_rgb8(&file, target).is_err());
    assert_eq!(dst, [99; 3]);
    let target = PixelViewMut::from_bytes(&mut dst, 1, 1, PixelFormat::RGB8_DISPLAY_P3).unwrap();
    dec.decode_into_rgb8(&file, target).unwrap();
    assert_eq!(dst, [10, 20, 30]);
}

#[cfg(any(feature = "quantize", feature = "imagequant", feature = "quantette"))]
#[test]
fn custom_quantizers_cannot_relabel_palettes_or_return_bad_indices() {
    struct BadPalette;
    impl Quantizer for BadPalette {
        fn name(&self) -> &'static str {
            "bad"
        }
        fn quantize_rgba(
            &self,
            view: PixelView<'_>,
        ) -> Result<QuantizeOutput, whereat::At<PngError>> {
            let index = u8::from(view.format() == &PixelFormat::RGBA8_SRGB);
            Ok(QuantizeOutput::new(
                PixelFormat::RGBA8_SRGB,
                vec![[0, 0, 0, 255]],
                vec![index],
            ))
        }
    }
    for format in [PixelFormat::RGBA8_DISPLAY_P3, PixelFormat::RGBA8_SRGB] {
        let view = PixelView::from_bytes(&[1, 2, 3, 255], 1, 1, format).unwrap();
        let err = encode_indexed(
            view,
            &lossless(),
            &BadPalette,
            None,
            &Unstoppable,
            &Unstoppable,
        )
        .unwrap_err();
        assert!(matches!(err.error(), PngError::Internal(..)));
    }
}
