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
    let cfg = PngEncoderConfig::default();
    let frames = [ApngFrameInput::new(view.reborrow(), 1, 10)];
    let gate = QualityGate::MaxDeltaE(0.01);
    for err in [
        cfg.encode_request()
            .encode_quantized(view.reborrow(), &q)
            .unwrap_err(),
        cfg.encode_request()
            .encode_auto(view.reborrow(), &q, gate)
            .unwrap_err(),
        cfg.encode_request()
            .encode_apng_quantized(&frames, 0, &q)
            .unwrap_err(),
        cfg.encode_request()
            .encode_apng_auto(&frames, 0, &q, gate)
            .unwrap_err(),
    ] {
        assert!(matches!(err.error(), PngError::InvalidInput(_)), "{err:?}");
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

fn lossless() -> PngEncoderConfig {
    PngEncoderConfig::default()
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
        let cfg = lossless().with_png_metadata(PngMetadata::new().with_srgb_intent(intent));
        let frames = [
            ApngFrameInput::new(view.reborrow(), 1, 10),
            ApngFrameInput::new(view.reborrow(), 2, 10),
        ];
        let still = cfg
            .encode_request()
            .encode(view.reborrow())
            .unwrap()
            .into_vec();
        let animation = cfg
            .encode_request()
            .encode_apng(&frames, 0)
            .unwrap()
            .into_vec();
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
            let native = PngDecoderConfig::strict()
                .decode_request()
                .decode(file)
                .unwrap();
            assert_eq!(native.pixels.format(), &format);
            assert_eq!(native.info.srgb_intent, intent);
            let copied = lossless()
                .with_png_metadata(PngMetadata::from_info(&native.info))
                .encode_request()
                .encode(native.pixels.as_view())
                .unwrap()
                .into_vec();
            assert_eq!(copied, still);
            let shared = PngDecoderConfig::new().decode(file).unwrap();
            assert_eq!(shared.pixels().format(), &format);
        }
        let decoded = PngDecoderConfig::strict()
            .decode_request()
            .decode_apng(&animation)
            .unwrap();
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
    let file = PngEncoderConfig::default()
        .encode_request()
        .encode_apng(&[ApngFrameInput::new(view, 1, 3)], 0)
        .unwrap()
        .into_vec();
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
    let decoded = PngDecoderConfig::strict()
        .decode_request()
        .decode_apng(&file)
        .unwrap();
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
    let cfg = PngEncoderConfig::default();
    for alpha in [255, 120] {
        let bytes = [55, 24, 91, alpha, 80, 44, 190, 255];
        let view = PixelView::from_bytes(&bytes, 2, 1, PixelFormat::RGBA8_DISPLAY_P3).unwrap();
        let frames = [ApngFrameInput::new(view.reborrow(), 1, 10)];
        for data in [
            cfg.encode_request()
                .encode_quantized(view.reborrow(), &q)
                .unwrap()
                .into_vec(),
            cfg.encode_request()
                .encode_auto(view.reborrow(), &q, QualityGate::MaxDeltaE(1.0))
                .unwrap()
                .into_vec(),
            cfg.encode_request()
                .encode_apng_quantized(&frames, 0, &q)
                .unwrap()
                .into_vec(),
            cfg.encode_request()
                .encode_apng_auto(&frames, 0, &q, QualityGate::MaxDeltaE(1.0))
                .unwrap()
                .into_vec(),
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
            let native = PngDecoderConfig::strict()
                .decode_request()
                .decode(&data)
                .unwrap();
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
        lossless()
            .with_png_metadata(PngMetadata::new().with_srgb_intent(Some(0)))
            .encode_request()
            .encode(view.reborrow())
            .is_err()
    );
    assert!(
        lossless()
            .with_png_metadata(PngMetadata::new().with_cicp(Some(zenpixels::Cicp::SRGB)))
            .encode_request()
            .encode(view.reborrow())
            .is_err()
    );
    let associated = PixelFormat::RGBA8_SRGB
        .with_alpha(AlphaMode::Premultiplied)
        .unwrap();
    assert!(
        lossless()
            .encode_request()
            .encode(srgb.reborrow().with_format(&associated).unwrap())
            .is_err()
    );
    let frames = [
        ApngFrameInput::new(view, 1, 10),
        ApngFrameInput::new(srgb, 1, 10),
    ];
    assert!(
        PngEncoderConfig::default()
            .encode_request()
            .encode_apng(&frames, 0)
            .is_err()
    );
}

#[test]
fn invalid_ihdr_retains_probe_trace() {
    let mut png = [0; 33];
    png[..16].copy_from_slice(b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR");
    let err = detect::probe(&png).unwrap_err();
    assert_eq!(err.error(), &detect::ProbeError::Malformed);
    let files: Vec<_> = err
        .frames()
        .filter_map(|f| f.location())
        .map(|loc| loc.file())
        .collect();
    assert!(files.len() >= 2, "{files:?}");
    assert!(files.last().unwrap().ends_with("detect.rs"));
    // And a genuinely truncated header still reports ProbeError::Truncated.
    let short_err = detect::probe(&png[..20]).unwrap_err();
    assert_eq!(short_err.error(), &detect::ProbeError::Truncated);
}

#[test]
fn direct_decode_checks_color_before_writing() {
    use zenpixels::PixelViewMut;
    let view = PixelView::from_bytes(&[10, 20, 30], 1, 1, PixelFormat::RGB8_DISPLAY_P3).unwrap();
    let file = lossless().encode_request().encode(view).unwrap().into_vec();
    let dec = PngDecoderConfig::new();
    let mut dst = [99; 3];
    let target = PixelViewMut::from_bytes(&mut dst, 1, 1, PixelFormat::RGB8_SRGB).unwrap();
    assert!(dec.decode_into_rgb8(&file, target).is_err());
    assert_eq!(dst, [99; 3]);
    let target = PixelViewMut::from_bytes(&mut dst, 1, 1, PixelFormat::RGB8_DISPLAY_P3).unwrap();
    dec.decode_into_rgb8(&file, target).unwrap();
    assert_eq!(dst, [10, 20, 30]);
}

#[cfg(any(feature = "quantize", feature = "imagequant", feature = "__quantette"))]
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
        let err = lossless()
            .encode_request()
            .encode_quantized(view, &BadPalette)
            .unwrap_err();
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
    let cfg = PngEncoderConfig::default().with_compression_deadline(TimeoutOnPoll::new(1));
    let file = cfg
        .encode_request()
        .encode(view.reborrow())
        .unwrap()
        .into_vec();
    assert_eq!(
        PngDecoderConfig::strict()
            .decode_request()
            .decode(&file)
            .unwrap()
            .pixels
            .row(0),
        view.row(0)
    );
    let frames = [ApngFrameInput::new(view.reborrow(), 1, 10)];
    let apng = PngEncoderConfig::default();
    let animation = apng
        .encode_request()
        .encode_apng(&frames, 0)
        .unwrap()
        .into_vec();
    let timeout = || StopOnly::new(TimeoutOnPoll::new(1));
    let t1 = timeout();
    let t2 = timeout();
    let t3 = timeout();
    let t4 = timeout();
    for err in [
        cfg.encode_request()
            .with_pulse(&t1)
            .encode(view.reborrow())
            .unwrap_err(),
        PngDecoderConfig::strict()
            .decode_request()
            .with_pulse(&t2)
            .decode(&file)
            .unwrap_err(),
        apng.encode_request()
            .with_pulse(&t3)
            .encode_apng(&frames, 0)
            .unwrap_err(),
        PngDecoderConfig::strict()
            .decode_request()
            .with_pulse(&t4)
            .decode_apng(&animation)
            .unwrap_err(),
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
    let cfg = PngEncoderConfig::default();
    let gate = QualityGate::MaxMpe(0.01);
    // Move the one-shot failure past preflight and into the backend without
    // depending on a particular number of preflight checks.
    for route in 0..4 {
        let mut reached = false;
        for n in 1..=32 {
            let stop = TimeoutOnPoll::new(n);
            let pulse = how_far::StopOnly::borrowed(&stop);
            let err = match route {
                0 => cfg
                    .encode_request()
                    .with_pulse(&pulse)
                    .encode_quantized(view.reborrow(), &q)
                    .unwrap_err(),
                1 => cfg
                    .encode_request()
                    .with_pulse(&pulse)
                    .encode_auto(view.reborrow(), &q, gate)
                    .unwrap_err(),
                2 => cfg
                    .encode_request()
                    .with_pulse(&pulse)
                    .encode_apng_quantized(&frames, 0, &q)
                    .unwrap_err(),
                _ => cfg
                    .encode_request()
                    .with_pulse(&pulse)
                    .encode_apng_auto(&frames, 0, &q, gate)
                    .unwrap_err(),
            };
            assert_eq!(err.error().as_stop_reason(), Some(StopReason::TimedOut));
            if err.crate_info().is_some_and(|c| c.name() == "zenquant") {
                assert!(matches!(
                    err.error(),
                    PngError::Stopped(StopReason::TimedOut)
                ));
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

#[cfg(any(feature = "imagequant", feature = "__quantette"))]
#[test]
fn optional_backends_honor_a_one_shot_timeout() {
    let view = PixelView::from_bytes(&[1, 2, 3, 255], 1, 1, PixelFormat::RGBA8_SRGB).unwrap();
    let mut backends: Vec<Box<dyn Quantizer>> = Vec::new();
    #[cfg(feature = "imagequant")]
    backends.push(Box::new(ImagequantQuantizer::default()));
    #[cfg(feature = "__quantette")]
    backends.push(Box::new(QuantetteQuantizer::default()));
    for q in backends {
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
        let data = lossless().encode_request().encode(view).unwrap();
        let decoded = PngDecoderConfig::strict()
            .decode_request()
            .decode(data.data())
            .unwrap();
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
    let result = lossless()
        .encode_request()
        .encode_auto(view.reborrow(), &q, QualityGate::MaxDeltaE(0.03))
        .unwrap();
    assert!(!result.is_indexed());
    let decoded = PngDecoderConfig::strict()
        .decode_request()
        .decode(result.data())
        .unwrap();
    assert_eq!(decoded.pixels.format(), view.format());
    assert_eq!(decoded.pixels.row(31), view.row(31));
    assert!(
        lossless()
            .encode_request()
            .encode_quantized(view.reborrow(), &q)
            .is_err()
    );
    let frames = [ApngFrameInput::new(view, 1, 10)];
    let cfg = PngEncoderConfig::default();
    assert!(
        !cfg.encode_request()
            .encode_apng_auto(&frames, 0, &q, QualityGate::MaxMpe(1.0))
            .unwrap()
            .is_indexed()
    );
    assert!(
        cfg.encode_request()
            .encode_apng_quantized(&frames, 0, &q)
            .is_err()
    );
}

#[test]
fn apng_rejects_mixed_orientation_and_provenance_before_encoding() {
    let view = PixelView::from_bytes(&[12, 23, 34, 255], 1, 1, PixelFormat::RGBA8_SRGB).unwrap();
    let cfg = PngEncoderConfig::default();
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
        let err = cfg.encode_request().encode_apng(&frames, 0).unwrap_err();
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
    let cfg = lossless();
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
            let still = cfg
                .encode_request()
                .encode_auto(view.reborrow(), &q, gate)
                .unwrap();
            let frames = [
                ApngFrameInput::new(view.reborrow(), 1, 10),
                ApngFrameInput::new(view.reborrow(), 2, 10),
            ];
            let anim = cfg
                .encode_request()
                .encode_apng_auto(&frames, 0, &q, gate)
                .unwrap();
            let indexed = cfg
                .encode_request()
                .encode_apng_quantized(&frames, 0, &q)
                .unwrap();
            assert!(still.is_indexed());
            assert_eq!(still.quality_loss() == Some(0.0), mask == 1);
            (
                still.data().to_vec(),
                still.quality_loss(),
                anim.data().to_vec(),
                anim.quality_loss(),
                indexed.into_vec(),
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
    let png = lossless().encode_request().encode(view).unwrap().into_vec();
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
    let cfg =
        lossless().with_png_metadata(PngMetadata::new().with_content_light_level_raw(Some(raw)));
    let gate = QualityGate::MaxDeltaE(1.0);
    let still = cfg
        .encode_request()
        .encode_auto(view.reborrow(), &q, gate)
        .unwrap();
    assert!(matches!(
        cfg.encode_request()
            .encode_quantized(view.reborrow(), &q)
            .unwrap_err()
            .error(),
        PngError::InvalidInput(_)
    ));
    let frames = [ApngFrameInput::new(view, 1, 10)];
    assert!(matches!(
        cfg.encode_request()
            .encode_apng_quantized(&frames, 0, &q)
            .unwrap_err()
            .error(),
        PngError::InvalidInput(_)
    ));
    let animation = cfg
        .encode_request()
        .encode_apng_auto(&frames, 0, &q, gate)
        .unwrap();
    for result in [still, animation] {
        assert!(!result.is_indexed());
        let decoded = PngDecoderConfig::strict()
            .decode_request()
            .decode(result.data())
            .unwrap();
        assert_eq!(decoded.info.content_light_level_raw, Some(raw));
        for (y, row) in decoded.pixels.as_view().rows().enumerate() {
            assert_eq!(row, frames[0].pixels.row(y as u32));
        }
    }
}

// =============================================================================
// v2 Pre-indexed PNG, strict() limits+checksums, GRAYA8 downcast, alpha-first
// palette sorting, and __quantette alpha rejection tests
// =============================================================================

fn find_chunk<'a>(png: &'a [u8], tag: &[u8; 4]) -> Option<&'a [u8]> {
    let mut pos = 8;
    while pos + 12 <= png.len() {
        let len = u32::from_be_bytes(png[pos..pos + 4].try_into().unwrap()) as usize;
        let t = &png[pos + 4..pos + 8];
        if t == tag {
            return Some(&png[pos + 8..pos + 8 + len]);
        }
        pos += 12 + len;
    }
    None
}

#[test]
fn preindexed_encode_verbatim_plte_trns_bit_depths_strided_and_rejections() {
    // Palette with deliberate non-sorted order AND duplicate RGB entries.
    let dup_colors: Vec<[u8; 3]> = vec![[10, 20, 30], [10, 20, 30], [200, 100, 50], [10, 20, 30]];
    let pal = Palette::from_rgb(&dup_colors).unwrap();
    assert_eq!(pal.len(), 4);
    assert_eq!(pal.min_bit_depth(), 2);

    // 5x3 image with non-zero stride padding (stride = 8, padding = 0xAA).
    let (w, h, stride) = (5u32, 3u32, 8usize);
    let mut strided = vec![0xAAu8; stride * h as usize];
    let logical: Vec<u8> = (0..(w * h) as usize).map(|i| (i % 4) as u8).collect();
    for y in 0..h as usize {
        strided[y * stride..y * stride + w as usize]
            .copy_from_slice(&logical[y * w as usize..(y + 1) * w as usize]);
    }

    // Verbatim tRNS including trailing 255 byte.
    let trns_alpha = [0u8, 128, 255, 255];

    for (depth, expected_bd) in [
        (IndexedBitDepth::Auto, png::BitDepth::Two),
        (IndexedBitDepth::Bit2, png::BitDepth::Two),
        (IndexedBitDepth::Bit4, png::BitDepth::Four),
        (IndexedBitDepth::Bit8, png::BitDepth::Eight),
    ] {
        let img = IndexedImage::new_strided(w, h, stride, &strided, pal.as_ref())
            .unwrap()
            .with_alpha(&trns_alpha)
            .unwrap()
            .with_bit_depth(depth)
            .unwrap();
        let encoded = encode_indexed(&img).unwrap();
        assert!(encoded.is_indexed());

        // Raw PLTE and tRNS chunks preserved byte-for-byte.
        assert_eq!(
            find_chunk(encoded.data(), b"PLTE"),
            Some(pal.as_rgb_bytes())
        );
        assert_eq!(find_chunk(encoded.data(), b"tRNS"), Some(&trns_alpha[..]));

        // Independent png 0.18 decode (identity + expanded RGBA).
        let mut dec = png::Decoder::new(std::io::Cursor::new(encoded.data()));
        dec.set_transformations(png::Transformations::IDENTITY);
        let reader = dec.read_info().unwrap();
        assert_eq!(reader.info().color_type, png::ColorType::Indexed);
        assert_eq!(reader.info().bit_depth, expected_bd);
        assert_eq!(reader.info().palette.as_deref(), Some(pal.as_rgb_bytes()));
        assert_eq!(reader.info().trns.as_deref(), Some(&trns_alpha[..]));

        let mut exp = png::Decoder::new(std::io::Cursor::new(encoded.data()));
        exp.set_transformations(png::Transformations::EXPAND);
        let mut r = exp.read_info().unwrap();
        let mut buf = vec![0u8; r.output_buffer_size().unwrap()];
        let info = r.next_frame(&mut buf).unwrap();
        assert_eq!(info.color_type, png::ColorType::Rgba);
        let expected_rgba: Vec<u8> = logical
            .iter()
            .flat_map(|&idx| {
                let c = dup_colors[idx as usize];
                [c[0], c[1], c[2], trns_alpha[idx as usize]]
            })
            .collect();
        assert_eq!(&buf[..info.buffer_size()], &expected_rgba[..]);
    }

    // 1-bit palette without tRNS via EncodeRequest::encode_indexed.
    let pal1 = Palette::from_rgb(&[[0, 0, 0], [255, 255, 255]]).unwrap();
    let idx1 = [0u8, 1, 1, 0, 1, 0];
    let img1 = IndexedImage::new(3, 2, &idx1, pal1.as_ref())
        .unwrap()
        .with_bit_depth(IndexedBitDepth::Bit1)
        .unwrap();
    let enc1 = PngEncoderConfig::default()
        .with_compression(Compression::Fast)
        .encode_request()
        .encode_indexed(&img1)
        .unwrap();
    assert_eq!(find_chunk(enc1.data(), b"tRNS"), None);
    let mut d1 = png::Decoder::new(std::io::Cursor::new(enc1.data()));
    d1.set_transformations(png::Transformations::IDENTITY);
    let r1 = d1.read_info().unwrap();
    assert_eq!(r1.info().color_type, png::ColorType::Indexed);
    assert_eq!(r1.info().bit_depth, png::BitDepth::One);

    // Error rejections.
    assert!(Palette::new(vec![]).is_err());
    assert!(Palette::new(vec![[0, 0, 0]; 257]).is_err());
    assert!(PaletteRef::from_rgb_bytes(&[1, 2]).is_err());
    assert!(IndexedImage::new(3, 1, &[0, 1], pal1.as_ref()).is_err()); // short buffer
    assert!(IndexedImage::new_strided(4, 1, 2, &[0, 0, 0], pal1.as_ref()).is_err()); // stride < width
    assert!(
        IndexedImage::new(2, 1, &[0, 1], pal1.as_ref())
            .unwrap()
            .with_alpha(&[255, 255, 255])
            .is_err()
    ); // alpha > palette
    // Palette length 4 exceeds Bit1 (max 2).
    assert!(
        IndexedImage::new(2, 2, &[0, 1, 2, 3], pal.as_ref())
            .unwrap()
            .with_bit_depth(IndexedBitDepth::Bit1)
            .is_err()
    );
    // Out-of-range index (index 4 for 4-entry palette).
    assert!(encode_indexed(&IndexedImage::new(2, 1, &[0, 4], pal.as_ref()).unwrap()).is_err());
    // Grayscale ICC profile rejected on indexed PNG (PNG spec requires RGB ICC for color_type 3).
    let zenpixels_convert::icc_profiles::SynthesizedIcc::Profile(gray_icc) =
        zenpixels_convert::icc_profiles::SynthesizedIcc::for_gray_cicp(
            zenpixels::Cicp::BT2100_PQ_RGB,
        )
    else {
        panic!("expected synthesized gray ICC profile");
    };
    let meta = zencodec::Metadata::none().with_icc(gray_icc.as_ref());
    assert!(
        PngEncoderConfig::default()
            .encode_request()
            .with_metadata(&meta)
            .encode_indexed(&IndexedImage::new(2, 1, &[0, 1], pal1.as_ref()).unwrap())
            .is_err()
    );
}

#[test]
fn strict_decoder_enforces_dos_limits_and_checksums_directly_and_via_zencodec() {
    use zencodec::decode::{Decode, DecodeJob, DecoderConfig as _};

    let strict = PngDecoderConfig::strict();
    assert_eq!(
        strict.max_pixels(),
        Some(PngDecoderConfig::DEFAULT_MAX_PIXELS)
    );
    assert_eq!(
        strict.max_memory_bytes(),
        Some(PngDecoderConfig::DEFAULT_MAX_MEMORY)
    );
    assert!(strict.verify_checksums());

    // 1. Huge IHDR rejected at pixel cap (LimitExceeded) both directly and via zencodec.
    let huge_seed = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/fuzz/regression/huge-ihdr-gray8-2147483647sq.png"
    ))
    .unwrap();
    let direct_err = strict.decode_request().decode(&huge_seed).unwrap_err();
    assert!(matches!(direct_err.error(), PngError::LimitExceeded(_)));
    let codec_err = strict
        .clone()
        .job()
        .decoder(std::borrow::Cow::Borrowed(&huge_seed), &[])
        .and_then(|d| d.decode())
        .unwrap_err();
    assert!(matches!(
        codec_err.error().category(),
        zencodec::ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(_))
    ));

    // 2. Corrupt IDAT CRC-32 and corrupt zlib Adler-32 rejected both directly and via zencodec.
    let good = encode_rgb8(4, 4, &[42u8; 4 * 4 * 3]).unwrap().into_vec();
    let mut bad_crc = good.clone();
    // Flip last byte of IDAT CRC (right before 12-byte IEND chunk).
    let idat_crc_last = bad_crc.len() - 12 - 1;
    bad_crc[idat_crc_last] ^= 0xFF;

    let mut bad_adler = good.clone();
    // Flip Adler-32 byte inside IDAT (4 bytes before IDAT CRC), then recompute IDAT CRC so ONLY Adler-32 is bad.
    let idat_pos = bad_adler.windows(4).position(|w| w == b"IDAT").unwrap() - 4;
    let idat_len =
        u32::from_be_bytes(bad_adler[idat_pos..idat_pos + 4].try_into().unwrap()) as usize;
    let payload_start = idat_pos + 8;
    let payload_end = payload_start + idat_len;
    bad_adler[payload_end - 1] ^= 0xFF;
    let fresh_crc = zenflate::crc32(0, &bad_adler[idat_pos + 4..payload_end]);
    bad_adler[payload_end..payload_end + 4].copy_from_slice(&fresh_crc.to_be_bytes());

    for (label, corrupt) in [("bad_crc", &bad_crc), ("bad_adler", &bad_adler)] {
        assert!(
            strict.decode_request().decode(corrupt).is_err(),
            "direct strict() must reject {label}"
        );
        let via_zencodec = strict
            .clone()
            .job()
            .decoder(std::borrow::Cow::Borrowed(corrupt), &[])
            .and_then(|d| d.decode());
        assert!(
            via_zencodec.is_err(),
            "zencodec strict() job must reject {label}"
        );
    }
}

#[test]
fn graya8_lossless_downcast_and_alpha_first_palette_sorting() {
    // 1. Opaque GRAYA8 -> Gray8 (or sub-byte Gray) with bit-identical roundtrip.
    let (w, h) = (16u32, 16u32);
    let opaque_ga: Vec<u8> = (0..(w * h) as usize)
        .flat_map(|i| [(i % 256) as u8, 255])
        .collect();
    let opaque_view = PixelView::from_bytes(&opaque_ga, w, h, PixelFormat::GRAYA8_SRGB).unwrap();
    let opaque_png = PngEncoderConfig::default()
        .encode_request()
        .encode(opaque_view)
        .unwrap();
    let mut r1 = png::Decoder::new(std::io::Cursor::new(opaque_png.data()))
        .read_info()
        .unwrap();
    assert_eq!(r1.info().color_type, png::ColorType::Grayscale);
    let mut b1 = vec![0u8; r1.output_buffer_size().unwrap()];
    let i1 = r1.next_frame(&mut b1).unwrap();
    for (idx, &g) in b1[..i1.buffer_size()].iter().enumerate() {
        assert_eq!(g, opaque_ga[idx * 2]);
    }

    // 2. Opaque binary-level GRAYA8 (0 and 255) -> 1-bit Grayscale.
    let bin_ga: Vec<u8> = (0..(w * h) as usize)
        .flat_map(|i| [if i % 2 == 0 { 0 } else { 255 }, 255])
        .collect();
    let bin_view = PixelView::from_bytes(&bin_ga, w, h, PixelFormat::GRAYA8_SRGB).unwrap();
    let bin_png = PngEncoderConfig::default()
        .encode_request()
        .encode(bin_view)
        .unwrap();
    let r2 = png::Decoder::new(std::io::Cursor::new(bin_png.data()))
        .read_info()
        .unwrap();
    assert_eq!(r2.info().color_type, png::ColorType::Grayscale);
    assert_eq!(r2.info().bit_depth, png::BitDepth::One);

    // 3. GRAYA8 with single transparent gray level (value 0 only when alpha=0; all opaque >= 1) -> Grayscale + tRNS.
    let trns_ga: Vec<u8> = (0..(w * h) as usize)
        .flat_map(|i| {
            if i % 11 == 0 {
                [0u8, 0]
            } else {
                [((i % 250) + 1) as u8, 255]
            }
        })
        .collect();
    let trns_view = PixelView::from_bytes(&trns_ga, w, h, PixelFormat::GRAYA8_SRGB).unwrap();
    let trns_png = PngEncoderConfig::default()
        .encode_request()
        .encode(trns_view)
        .unwrap();
    let mut dec3 = png::Decoder::new(std::io::Cursor::new(trns_png.data()));
    dec3.set_transformations(png::Transformations::EXPAND);
    let mut r3 = dec3.read_info().unwrap();
    assert_eq!(r3.info().color_type, png::ColorType::Grayscale);
    assert!(r3.info().trns.is_some());
    let mut b3 = vec![0u8; r3.output_buffer_size().unwrap()];
    let i3 = r3.next_frame(&mut b3).unwrap();
    assert_eq!(&b3[..i3.buffer_size()], &trns_ga[..]);

    // 4. Palette alpha-first sorting: 1 transparent color + 200 distinct opaque colors
    //    must emit a minimal 1-byte tRNS chunk (alpha < 255 sorted to index 0).
    let (pw, ph) = (32u32, 32u32);
    let mut rgba = Vec::with_capacity((pw * ph * 4) as usize);
    for i in 0..(pw * ph) as usize {
        if i == 0 {
            // Bright semi-transparent color (high luminance, so luminance-only sorting would put it near index 200!).
            rgba.extend_from_slice(&[250, 250, 250, 128]);
        } else {
            let c = (i % 200) as u8;
            rgba.extend_from_slice(&[c, (c.wrapping_mul(3)) % 200, (c.wrapping_mul(7)) % 200, 255]);
        }
    }
    let pal_png = encode_rgba8(pw, ph, &rgba).unwrap();
    let trns_chunk = find_chunk(pal_png.data(), b"tRNS").expect("indexed RGBA should emit tRNS");
    assert_eq!(
        trns_chunk,
        &[128u8],
        "alpha < 255 entry must sort before opaque entries for minimal 1-byte tRNS"
    );
    let mut dec4 = png::Decoder::new(std::io::Cursor::new(pal_png.data()));
    dec4.set_transformations(png::Transformations::EXPAND);
    let mut r4 = dec4.read_info().unwrap();
    assert_eq!(r4.info().color_type, png::ColorType::Indexed);
    let mut b4 = vec![0u8; r4.output_buffer_size().unwrap()];
    let i4 = r4.next_frame(&mut b4).unwrap();
    assert_eq!(&b4[..i4.buffer_size()], &rgba[..]);
}

#[cfg(feature = "__quantette")]
#[test]
fn quantette_rejects_transparent_pixels() {
    let rgba = [
        255u8, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 0, 255, 255, 0, 255,
    ];
    let view = PixelView::from_bytes(&rgba, 2, 2, PixelFormat::RGBA8_SRGB).unwrap();
    let err = QuantetteQuantizer::default()
        .quantize_rgba(view, None)
        .unwrap_err();
    assert!(
        matches!(err.error(), PngError::InvalidInput(_)),
        "__quantette must loudly reject transparent pixels, got {err:?}"
    );
}
