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
        pulse: None,
    };
    let gate = QualityGate::MaxDeltaE(0.01);
    for err in [
        encode_indexed(view.reborrow(), &cfg.encode, &q, None, None).unwrap_err(),
        encode_auto(view.reborrow(), &cfg.encode, &q, gate, None, None).unwrap_err(),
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
        let still = encode_rgba8(view.reborrow(), None, &cfg.encode, None).unwrap();
        let animation = encode_apng(&frames, &cfg, None, None).unwrap();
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
            let native = decode(file, &PngDecodeConfig::strict(), None).unwrap();
            assert_eq!(native.pixels.format(), &format);
            assert_eq!(native.info.srgb_intent, intent);
            let copied = encode(
                native.pixels.as_view(),
                None,
                &lossless().with_source_color(&native.info),
                None,
            )
            .unwrap();
            assert_eq!(copied, still);
            let shared = PngDecoderConfig::new().decode(file).unwrap();
            assert_eq!(shared.pixels().format(), &format);
        }
        let decoded = decode_apng(&animation, &PngDecodeConfig::strict(), None).unwrap();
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
        None,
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
    let decoded = decode_apng(&file, &PngDecodeConfig::strict(), None).unwrap();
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
            pulse: None,
        };
        for data in [
            encode_indexed(view.reborrow(), &cfg.encode, &q, None, None).unwrap(),
            encode_auto(
                view.reborrow(),
                &cfg.encode,
                &q,
                QualityGate::MaxDeltaE(1.0),
                None,
                None,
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
            let native = decode(&data, &PngDecodeConfig::strict(), None).unwrap();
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
    assert!(encode_rgb8(view.reborrow(), None, &lossless(), None).is_err());
    assert!(
        encode(
            view.reborrow(),
            None,
            &lossless().with_srgb_intent(Some(0)),
            None
        )
        .is_err()
    );
    assert!(
        encode(
            view.reborrow(),
            None,
            &lossless().with_cicp(Some(zenpixels::Cicp::SRGB)),
            None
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
            None
        )
        .is_err()
    );
    let frames = [
        ApngFrameInput::new(view, 1, 10),
        ApngFrameInput::new(srgb, 1, 10),
    ];
    assert!(encode_apng(&frames, &ApngEncodeConfig::default(), None, None).is_err());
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
    let file = encode(view, None, &lossless(), None).unwrap();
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
            _pulse: Option<&dyn how_far::Pulse>,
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
        let err = encode_indexed(view, &lossless(), &BadPalette, None, None).unwrap_err();
        assert!(matches!(err.error(), PngError::Internal(..)));
    }
}

struct TimeoutOnPoll(std::sync::atomic::AtomicUsize);

impl TimeoutOnPoll {
    fn new(n: usize) -> Self {
        Self(n.into())
    }
}

impl enough::Stop for TimeoutOnPoll {
    fn check(&self) -> Result<(), enough::StopReason> {
        if self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed) == 1 {
            return Err(enough::StopReason::TimedOut);
        }
        Ok(())
    }
}

#[test]
fn one_pulse_aborts_native_jobs_but_the_soft_deadline_still_returns_a_file() {
    use how_far::StopOnly;
    let view = PixelView::from_bytes(&[11, 22, 33, 150], 1, 1, PixelFormat::RGBA8_SRGB).unwrap();
    let cfg = EncodeConfig::default().with_compression_deadline(TimeoutOnPoll::new(1));
    let file = encode(view.reborrow(), None, &cfg, None).unwrap();
    assert_eq!(
        decode(&file, &PngDecodeConfig::strict(), None)
            .unwrap()
            .pixels
            .row(0),
        view.row(0)
    );
    let frames = [ApngFrameInput::new(view.reborrow(), 1, 10)];
    let apng = ApngEncodeConfig::default();
    let animation = encode_apng(&frames, &apng, None, None).unwrap();
    let timeout = || StopOnly::new(TimeoutOnPoll::new(1));
    for err in [
        encode(view.reborrow(), None, &cfg, Some(&timeout())).unwrap_err(),
        decode(&file, &PngDecodeConfig::strict(), Some(&timeout())).unwrap_err(),
        encode_apng(&frames, &apng, None, Some(&timeout())).unwrap_err(),
        decode_apng(&animation, &PngDecodeConfig::strict(), Some(&timeout())).unwrap_err(),
    ] {
        assert!(matches!(
            err.error(),
            PngError::Stopped(enough::StopReason::TimedOut)
        ));
    }
}

#[cfg(feature = "quantize")]
#[test]
fn one_shot_timeout_reaches_zenquant_on_every_palette_route() {
    use enough::{AsStopReason, StopReason};
    let pixels: Vec<_> = (0..512u16)
        .map(|i| [i as u8, (i >> 8) as u8, 0, 255u8])
        .collect();
    let view = PixelView::from_bytes(
        bytemuck::cast_slice(&pixels),
        32,
        16,
        PixelFormat::RGBA8_SRGB,
    )
    .unwrap();
    let frames = [
        ApngFrameInput::new(view.reborrow(), 1, 10),
        ApngFrameInput::new(view.reborrow(), 1, 10),
    ];
    let q = ZenquantQuantizer::new();
    let cfg = ApngEncodeConfig::default();
    let gate = QualityGate::MaxMpe(0.01);
    // Move the one-shot failure past preflight and into the backend without
    // depending on a particular number of preflight checks.
    for route in 0..4 {
        let mut reached = false;
        for n in 1..=32 {
            let stop = TimeoutOnPoll::new(n);
            let pulse = how_far::StopOnly::borrowed(&stop);
            let params = ApngEncodeParams {
                frames: &frames,
                config: &cfg,
                quantizer: &q,
                metadata: None,
                pulse: Some(&pulse),
            };
            let err = match route {
                0 => encode_indexed(view.reborrow(), &cfg.encode, &q, None, Some(&pulse))
                    .unwrap_err(),
                1 => encode_auto(view.reborrow(), &cfg.encode, &q, gate, None, Some(&pulse))
                    .unwrap_err(),
                2 => encode_apng_indexed(&params).unwrap_err(),
                _ => encode_apng_auto(&params, gate).unwrap_err(),
            };
            assert_eq!(err.error().as_stop_reason(), Some(StopReason::TimedOut));
            if matches!(
                err.error(),
                PngError::Quantize(zenquant::QuantizeError::Cancelled(StopReason::TimedOut))
            ) {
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
                reached = true;
                break;
            }
        }
        assert!(reached, "route {route} never polled inside zenquant");
    }
}

#[test]
fn default_multiframe_quantizer_forwards_the_borrowed_pulse() {
    struct Caller;
    impl Quantizer for Caller {
        fn name(&self) -> &str {
            "caller"
        }
        fn quantize_rgba(
            &self,
            view: PixelView<'_>,
            pulse: Option<&dyn how_far::Pulse>,
        ) -> Result<QuantizeOutput, whereat::At<PngError>> {
            assert_eq!((view.width(), view.height()), (1, 2));
            pulse.expect("forwarded pulse").check().unwrap();
            Ok(QuantizeOutput::new(
                view.format().clone(),
                vec![[1, 2, 3, 255]],
                vec![0; 2],
            ))
        }
    }
    let view = PixelView::from_bytes(&[1, 2, 3, 255], 1, 1, PixelFormat::RGBA8_SRGB).unwrap();
    let stop = TimeoutOnPoll::new(100);
    let pulse = how_far::StopOnly::borrowed(&stop);
    let result = Caller
        .quantize_multi_frame(&[view.reborrow(), view.reborrow()], Some(&pulse))
        .unwrap();
    assert_eq!(result.frame_indices, [vec![0], vec![0]]);
}

#[cfg(any(feature = "imagequant", feature = "quantette"))]
#[test]
fn optional_backends_honor_a_one_shot_timeout() {
    let view = PixelView::from_bytes(&[1, 2, 3, 255], 1, 1, PixelFormat::RGBA8_SRGB).unwrap();
    for name in available_backends() {
        let q = quantizer_by_name(name).unwrap();
        let pulse = how_far::StopOnly::new(TimeoutOnPoll::new(1));
        let err = q.quantize_rgba(view.reborrow(), Some(&pulse)).unwrap_err();
        assert!(matches!(
            err.error(),
            PngError::Stopped(enough::StopReason::TimedOut)
        ));
    }
}

#[test]
fn stale_companion_profile_does_not_override_current_samples() {
    use zenpixels::{Cicp, ColorOrigin};
    for profile in [
        zenpixels_convert::icc_profiles::DISPLAY_P3_V4,
        &b"unknown-icc"[..],
    ] {
        let origin =
            ColorOrigin::from_icc_cicp(Some(profile.into()), Some(Cicp::new(1, 13, 0, true)))
                .unwrap();
        let view = PixelView::from_bytes(&[11, 22, 33, 255], 1, 1, PixelFormat::RGBA8_SRGB)
            .unwrap()
            .with_origin(&origin);
        let data = encode(view, None, &lossless(), None).unwrap();
        let decoded = decode(&data, &PngDecodeConfig::strict(), None).unwrap();
        assert!(decoded.info.icc_profile.is_none());
        assert_eq!(decoded.info.cicp, origin.cicp());
        assert_eq!(decoded.pixels.format(), &PixelFormat::RGBA8_SRGB);
    }
}

#[cfg(feature = "quantize")]
#[test]
fn linear_pixels_never_pass_an_srgb_quality_gate() {
    let pixels: Vec<u8> = (0..1024u32)
        .flat_map(|i| [(i % 32) as u8, (i / 32) as u8, 0, 255])
        .collect();
    let fmt = PixelFormat::RGBA8_SRGB
        .with_transfer(zenpixels::Transfer::Linear)
        .unwrap();
    let view = PixelView::from_bytes(&pixels, 32, 32, fmt).unwrap();
    let q = ZenquantQuantizer::new().with_max_colors(4);
    let result = encode_auto(
        view.reborrow(),
        &lossless(),
        &q,
        QualityGate::MaxDeltaE(0.03),
        None,
        None,
    )
    .unwrap();
    assert!(!result.indexed);
    let decoded = decode(&result.data, &PngDecodeConfig::strict(), None).unwrap();
    assert_eq!(decoded.pixels.format(), view.format());
    assert_eq!(decoded.pixels.row(31), view.row(31));
    assert!(encode_indexed(view.reborrow(), &lossless(), &q, None, None).is_err());
    let frames = [ApngFrameInput::new(view, 1, 10)];
    let cfg = ApngEncodeConfig::default();
    let params = ApngEncodeParams {
        frames: &frames,
        config: &cfg,
        quantizer: &q,
        metadata: None,
        pulse: None,
    };
    assert!(
        !encode_apng_auto(&params, QualityGate::MaxMpe(1.0))
            .unwrap()
            .indexed
    );
    assert!(encode_apng_indexed(&params).is_err());
}

#[test]
fn apng_rejects_mixed_orientation_and_provenance_before_encoding() {
    let view = PixelView::from_bytes(&[12, 23, 34, 255], 1, 1, PixelFormat::RGBA8_SRGB).unwrap();
    let cfg = ApngEncodeConfig::default();
    let origin = zenpixels::ColorOrigin::gama_chrm();
    for other in [
        view.reborrow()
            .with_orientation(zenpixels::Orientation::Rotate90),
        view.reborrow().with_origin(&origin),
    ] {
        let frames = [
            ApngFrameInput::new(view.reborrow(), 1, 10),
            ApngFrameInput::new(other.reborrow(), 1, 10),
        ];
        let err = encode_apng(&frames, &cfg, None, None).unwrap_err();
        assert!(matches!(err.error(), PngError::InvalidBuffer(_)));
        #[cfg(feature = "quantize")]
        {
            let q = ZenquantQuantizer::new();
            let err = q
                .quantize_multi_frame(&[view.reborrow(), other], None)
                .unwrap_err();
            assert!(matches!(err.error(), PngError::InvalidBuffer(_)));
        }
    }
}

#[cfg(feature = "quantize")]
#[test]
fn padded_palette_scans_and_quality_gates_ignore_row_tails() {
    let cfg = ApngEncodeConfig::default().with_encode(lossless());
    let q = ZenquantQuantizer::new().with_max_colors(4);
    for mask in [1u8, 31] {
        let bytes: Vec<_> = (0..1024u32)
            .flat_map(|i| [(i % 32) as u8 & mask, (i / 32) as u8 & mask, 0, 255])
            .collect();
        let mut padded: Vec<_> = bytes
            .as_chunks::<128>()
            .0
            .iter()
            .flat_map(|r| r.iter().copied().chain([201, 74, 221, 120, 44]))
            .collect();
        padded.truncate(padded.len() - 5);
        let packed = PixelView::from_bytes(&bytes, 32, 32, PixelFormat::RGBA8_SRGB).unwrap();
        let strided = PixelView::new(&padded, 32, 32, 133, PixelFormat::RGBA8_SRGB).unwrap();
        let check = |view: PixelView<'_>| {
            let gate = QualityGate::MaxDeltaE(0.03);
            let still = encode_auto(view.reborrow(), &cfg.encode, &q, gate, None, None).unwrap();
            let frames = [
                ApngFrameInput::new(view.reborrow(), 1, 10),
                ApngFrameInput::new(view.reborrow(), 2, 10),
            ];
            let params = ApngEncodeParams {
                frames: &frames,
                config: &cfg,
                quantizer: &q,
                metadata: None,
                pulse: None,
            };
            let anim = encode_apng_auto(&params, gate).unwrap();
            let indexed = encode_apng_indexed(&params).unwrap();
            assert!(still.indexed);
            assert_eq!(still.quality_loss == 0.0, mask == 1);
            (
                still.data,
                still.quality_loss,
                anim.data,
                anim.quality_loss,
                indexed,
            )
        };
        assert_eq!(check(strided), check(packed));
    }
}
#[test]
fn untagged_float_still_checks_the_source_transfer() {
    use zenpixels::{AlphaMode, ColorSpace, PixelViewMut, SampleLayout};
    let rgb = PixelFormat::new(SampleLayout::RGB8, ColorSpace::LINEAR_SRGB).unwrap();
    let view = PixelView::from_bytes(&[128, 128, 128], 1, 1, rgb).unwrap();
    let png = encode(view, None, &lossless(), None).unwrap();
    let decoder = PngDecoderConfig::new();
    for (layout, channels, alpha) in [
        (SampleLayout::RGBF32, 3, AlphaMode::None),
        (SampleLayout::RGBAF32, 4, AlphaMode::Straight),
        (SampleLayout::GRAYF32, 1, AlphaMode::None),
    ] {
        let fmt = PixelFormat::new(layout, ColorSpace::untagged(channels, alpha)).unwrap();
        let mut data = [-1.0f32; 4];
        let dst = PixelViewMut::from_bytes(bytemuck::cast_slice_mut(&mut data), 1, 1, fmt).unwrap();
        let result = match layout {
            SampleLayout::RGBF32 => decoder.decode_into_rgb_f32(&png, dst),
            SampleLayout::RGBAF32 => decoder.decode_into_rgba_f32(&png, dst),
            _ => decoder.decode_into_gray_f32(&png, dst),
        };
        assert!(matches!(
            result.unwrap_err().error(),
            PngError::InvalidInput(_)
        ));
        assert_eq!(data, [-1.0; 4]);
    }
}

#[cfg(feature = "quantize")]
#[test]
fn raw_hdr_on_the_job_prevents_lossy_still_and_animation_palettes() {
    let pixels: Vec<u8> = (0..1024u32)
        .flat_map(|i| [(i % 32) as u8, (i / 32) as u8, 0, 255])
        .collect();
    let view = PixelView::from_bytes(&pixels, 32, 32, PixelFormat::RGBA8_SRGB).unwrap();
    let q = ZenquantQuantizer::new().with_max_colors(4);
    let raw = [10_000_001, 2_500_002];
    let cfg = lossless().with_content_light_level_raw(Some(raw));
    let gate = QualityGate::MaxDeltaE(1.0);
    let still = encode_auto(view.reborrow(), &cfg, &q, gate, None, None).unwrap();
    assert!(matches!(
        encode_indexed(view.reborrow(), &cfg, &q, None, None)
            .unwrap_err()
            .error(),
        PngError::InvalidInput(_)
    ));
    let frames = [ApngFrameInput::new(view, 1, 10)];
    let params = ApngEncodeParams {
        frames: &frames,
        config: &ApngEncodeConfig::default().with_encode(cfg),
        quantizer: &q,
        metadata: None,
        pulse: None,
    };
    assert!(matches!(
        encode_apng_indexed(&params).unwrap_err().error(),
        PngError::InvalidInput(_)
    ));
    let animation = encode_apng_auto(&params, gate).unwrap();
    for result in [still, animation] {
        assert!(!result.indexed);
        let decoded = decode(&result.data, &PngDecodeConfig::strict(), None).unwrap();
        assert_eq!(decoded.info.content_light_level_raw, Some(raw));
        for (y, row) in decoded.pixels.as_view().rows().enumerate() {
            assert_eq!(row, frames[0].pixels.row(y as u32));
        }
    }
}
