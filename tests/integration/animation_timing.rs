use enough::Unstoppable;
use std::borrow::Cow;
use zencodec::animation::FrameDuration;
use zencodec::decode::{AnimationFrameDecoder, DecodeJob, DecoderConfig};
use zencodec::encode::{AnimationFrameEncoder, EncodeJob, EncoderConfig};
use zenpixels::{PixelBuf, PixelFormat};
use zenpng::{PngDecoderConfig, PngEncoderConfig};

fn pixels() -> PixelBuf {
    PixelBuf::from_bytes([10, 20, 30, 255].repeat(12), 4, 3, PixelFormat::RGBA8_SRGB).unwrap()
}
fn wire_delays(bytes: &[u8]) -> Vec<(u16, u16)> {
    let mut offset = 8;
    let mut result = Vec::new();
    while offset < bytes.len() {
        let length = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        if &bytes[offset + 4..offset + 8] == b"fcTL" {
            let data = &bytes[offset + 8..offset + 8 + length];
            result.push((
                u16::from_be_bytes(data[20..22].try_into().unwrap()),
                u16::from_be_bytes(data[22..24].try_into().unwrap()),
            ));
        }
        offset += length + 12;
    }
    result
}

#[test]
fn fractional_zero_and_long_delays_are_exact_on_wire_and_decode() {
    let pixels = pixels();
    let durations = [(1001, 30000), (1, 65535), (0, 1), (65535, 1), (70, 1)];
    let mut encoder = PngEncoderConfig::new()
        .with_compression(zenpng::Compression::None)
        .job()
        .with_loop_count(Some(2))
        .animation_frame_encoder()
        .unwrap();
    for (numerator, denominator) in durations {
        encoder
            .push_frame(
                pixels.as_view(),
                FrameDuration::new(numerator, denominator).unwrap(),
                None,
            )
            .unwrap();
    }
    let encoded = encoder.finish(None).unwrap();
    assert_eq!(
        wire_delays(encoded.data()),
        durations.map(|(n, d)| (n as u16, d as u16))
    );
    let mut decoder = PngDecoderConfig::new()
        .job()
        .animation_frame_decoder(Cow::Borrowed(encoded.data()), &[PixelFormat::RGBA8_SRGB])
        .unwrap();
    assert_eq!(decoder.loop_count(), Some(2));
    for (n, d) in durations {
        let frame = decoder.render_next_frame(None).unwrap().unwrap();
        assert_eq!(frame.duration(), FrameDuration::new(n, d).unwrap());
        assert_eq!(frame.pixels().row(0), pixels.as_view().row(0));
    }
    assert!(decoder.render_next_frame(None).unwrap().is_none());
}

#[test]
fn rejected_timing_and_dimensions_do_not_accept_frames() {
    let pixels = pixels();
    let mut encoder = PngEncoderConfig::new()
        .with_compression(zenpng::Compression::None)
        .job()
        .with_canvas_size(4, 3)
        .animation_frame_encoder()
        .unwrap();
    for duration in [
        FrameDuration::new(65536, 1).unwrap(),
        FrameDuration::new(1, 65536).unwrap(),
        FrameDuration::new(u64::MAX, 1).unwrap(),
    ] {
        assert!(
            encoder
                .push_frame_exact(pixels.as_view(), duration, None)
                .is_err()
        );
    }
    let wrong = PixelBuf::from_bytes(vec![0; 4], 1, 1, PixelFormat::RGBA8_SRGB).unwrap();
    assert!(
        encoder
            .push_frame(wrong.as_view(), FrameDuration::from_millis(10), None)
            .is_err()
    );
    // Previously silently clipped to 65.535 seconds, though 70/1 fits APNG.
    encoder
        .push_frame(pixels.as_view(), FrameDuration::from_millis(70_000), None)
        .unwrap();
    let encoded = encoder.finish(None).unwrap();
    assert_eq!(wire_delays(encoded.data()), vec![(70, 1)]);
}

#[test]
fn native_zero_denominator_means_centiseconds_without_rounding() {
    let pixels = pixels();
    let bytes = pixels.as_view().to_contiguous_bytes().unwrap().into_owned();
    let frames = [
        zenpng::ApngFrameInput::new(
            zenpixels::PixelView::from_bytes(&bytes, 4, 3, zenpixels::PixelFormat::RGBA8_SRGB)
                .unwrap(),
            7,
            0,
        ),
        zenpng::ApngFrameInput::new(
            zenpixels::PixelView::from_bytes(&bytes, 4, 3, zenpixels::PixelFormat::RGBA8_SRGB)
                .unwrap(),
            1,
            30000,
        ),
    ];
    let config = zenpng::ApngEncodeConfig::default();
    let encoded = zenpng::encode_apng(&frames, &config, None, &Unstoppable, &Unstoppable).unwrap();
    let mut decoder = PngDecoderConfig::new()
        .job()
        .animation_frame_decoder(Cow::Borrowed(&encoded), &[])
        .unwrap();
    assert_eq!(
        decoder.render_next_frame(None).unwrap().unwrap().duration(),
        FrameDuration::new(7, 100).unwrap()
    );
    assert_eq!(
        decoder.render_next_frame(None).unwrap().unwrap().duration(),
        FrameDuration::new(1, 30000).unwrap()
    );
}

#[test]
fn animation_observes_job_and_call_cancellation_during_frame_copy_and_finish() {
    use enough::{Stop, StopReason};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use zencodec::errors::CategorizedError;
    use zencodec::how_far::{SharedPulse, StopOnly};
    use zencodec::{ErrorCategory, Pulse};
    struct Counter(Arc<AtomicUsize>, usize);
    impl Stop for Counter {
        fn check(&self) -> Result<(), StopReason> {
            if self.0.fetch_add(1, Ordering::Relaxed) >= self.1 {
                Err(StopReason::Cancelled)
            } else {
                Ok(())
            }
        }
    }
    let pixels = pixels();
    for job_token in [false, true] {
        let polls = Arc::new(AtomicUsize::new(0));
        let call = Counter(polls.clone(), 2);
        let call = StopOnly::borrowed(&call);
        let mut job = PngEncoderConfig::new().job();
        if job_token {
            job = job.with_pulse(SharedPulse::new(StopOnly::new(Counter(polls.clone(), 2))));
        }
        let mut enc = job.animation_frame_encoder().unwrap();
        let err = enc
            .push_frame(
                pixels.as_view(),
                FrameDuration::from_millis(10),
                (!job_token).then_some(&call as &dyn Pulse),
            )
            .unwrap_err();
        assert_eq!(
            err.category(),
            ErrorCategory::Stopped(StopReason::Cancelled)
        );
        assert!(
            polls.load(Ordering::Relaxed) >= 3,
            "must reach row-copy polling"
        );
    }
    let polls = Arc::new(AtomicUsize::new(0));
    let mut enc = PngEncoderConfig::new()
        .job()
        .with_pulse(SharedPulse::new(StopOnly::new(Counter(polls.clone(), 20))))
        .animation_frame_encoder()
        .unwrap();
    enc.push_frame(pixels.as_view(), FrameDuration::from_millis(10), None)
        .unwrap();
    polls.store(20, Ordering::Relaxed);
    assert_eq!(
        enc.finish(None).unwrap_err().category(),
        ErrorCategory::Stopped(StopReason::Cancelled)
    );
}

#[test]
fn limit_or_alpha_rejection_leaves_the_encoder_usable() {
    use zencodec::ResourceLimits;
    let source = pixels();
    let mut enc = PngEncoderConfig::new()
        .job()
        .with_limits(
            ResourceLimits::none()
                .with_max_pixels(12)
                .with_max_memory(48)
                .with_max_frames(1),
        )
        .animation_frame_encoder()
        .unwrap();
    let large = PixelBuf::from_bytes(vec![0; 52], 13, 1, PixelFormat::RGBA8_SRGB).unwrap();
    assert!(
        enc.push_frame(large.as_view(), FrameDuration::from_millis(10), None)
            .is_err()
    );
    let premultiplied = PixelBuf::from_bytes(
        vec![0; 48],
        4,
        3,
        PixelFormat::RGBA8_SRGB
            .with_alpha(zenpixels::AlphaMode::Premultiplied)
            .unwrap(),
    )
    .unwrap();
    assert!(
        enc.push_frame(
            premultiplied.as_view(),
            FrameDuration::from_millis(10),
            None
        )
        .is_err()
    );
    enc.push_frame(source.as_view(), FrameDuration::from_millis(10), None)
        .unwrap();
    assert!(
        enc.push_frame(source.as_view(), FrameDuration::from_millis(10), None)
            .is_err()
    );
    assert_eq!(
        wire_delays(enc.finish(None).unwrap().data()),
        vec![(1, 100)]
    );
}

#[test]
fn sixteen_bit_animation_preserves_all_sample_bits_and_color_signaling() {
    use zenpixels::{Primaries, Transfer};
    for transfer in [
        Transfer::Pq,
        Transfer::Hlg(zenpixels::HlgMode::Scene),
        Transfer::Linear,
    ] {
        let descriptor = PixelFormat::RGBA16_SRGB
            .with_transfer(transfer)
            .unwrap()
            .with_primaries(Primaries::Bt2020)
            .unwrap();
        let mut frames = Vec::new();
        for index in 0..3 {
            let values: Vec<u16> = (0..17 * 13 * 4)
                .map(|i| {
                    if i % 4 == 3 {
                        if i % 12 == 3 { 0 } else { 32767 }
                    } else {
                        (i * 271 + if index > 0 && i < 3 { 19 } else { 0 }) as u16
                    }
                })
                .collect();
            let bytes: Vec<_> = values.iter().flat_map(|v| v.to_ne_bytes()).collect();
            frames.push(PixelBuf::from_bytes(bytes, 17, 13, descriptor.clone()).unwrap());
        }
        let mut encoder = PngEncoderConfig::new()
            .job()
            .animation_frame_encoder()
            .unwrap();
        for pixels in &frames {
            encoder
                .push_frame(
                    pixels.as_view(),
                    FrameDuration::new(1001, 30000).unwrap(),
                    None,
                )
                .unwrap();
        }
        let output = encoder.finish(None).unwrap();
        assert_eq!(output.data()[24], 16, "IHDR sample depth");
        // Independently decode every emitted delta rectangle, including RGB
        // samples beneath zero alpha and their big-endian wire order.
        let mut oracle = png_main::Decoder::new(std::io::Cursor::new(output.data()))
            .read_info()
            .unwrap();
        let mut raw = vec![0; oracle.output_buffer_size().unwrap()];
        for source in &frames {
            let info = oracle.next_frame(&mut raw).unwrap();
            assert_eq!(info.bit_depth, png_main::BitDepth::Sixteen);
            assert_eq!(info.color_type, png_main::ColorType::Rgba);
            let control = oracle.info().frame_control.unwrap();
            assert_eq!(control.delay_num, 1001);
            assert_eq!(control.delay_den, 30000);
            assert_eq!(control.blend_op, png_main::BlendOp::Source);
            for y in 0..info.height {
                let view = source.as_view();
                let row = view.row(control.y_offset + y);
                let start = control.x_offset as usize * 8;
                let expected: Vec<u8> = row[start..start + info.width as usize * 8]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .flat_map(|&sample| u16::from_ne_bytes(sample).to_be_bytes())
                    .collect();
                let offset = y as usize * info.line_size;
                assert_eq!(&raw[offset..offset + info.line_size], expected);
            }
        }
        let mut decoder = PngDecoderConfig::new()
            .job()
            .animation_frame_decoder(Cow::Borrowed(output.data()), &[])
            .unwrap();
        for source in &frames {
            let frame = decoder.render_next_frame(None).unwrap().unwrap();
            assert_eq!(frame.pixels().format(), &descriptor);
            for y in 0..13 {
                assert_eq!(frame.pixels().row(y), source.as_view().row(y));
            }
            assert_eq!(frame.duration(), FrameDuration::new(1001, 30000).unwrap());
        }
    }
}

#[test]
#[allow(deprecated)] // Exercises the published best-effort job setters.
fn animation_inherits_frame_icc_and_enforces_decode_job_limits() {
    use std::sync::Arc;
    use zencodec::ResourceLimits;
    use zenpixels::ColorSpace;
    let icc = zenpixels_convert::icc_profiles::DISPLAY_P3_V4;
    let source = pixels();
    let spec = PixelFormat::new(
        source.format().layout(),
        ColorSpace::icc(
            Arc::from(icc),
            3,
            source.format().color().alpha(),
            zenpixels::RenderingIntent::default(),
        ),
    )
    .unwrap();
    let source = source.relabel_format(spec).unwrap();
    let mut encoder = PngEncoderConfig::new()
        .job()
        .with_unfiltered_metadata(zenmeta::metadata::filter(
            &zencodec::Metadata::none(),
            &zencodec::MetadataPolicy::PreserveExact,
        ))
        .animation_frame_encoder()
        .unwrap();
    encoder
        .push_frame(source.as_view(), FrameDuration::from_millis(10), None)
        .unwrap();
    // A different source color context is not silently relabeled as the first.
    assert!(
        encoder
            .push_frame(pixels().as_view(), FrameDuration::from_millis(10), None)
            .is_err()
    );
    encoder
        .push_frame(source.as_view(), FrameDuration::from_millis(20), None)
        .unwrap();
    let output = encoder.finish(None).unwrap();
    for limits in [
        ResourceLimits::none().with_max_frames(1),
        ResourceLimits::none().with_max_pixels(11),
        ResourceLimits::none().with_max_memory(47),
    ] {
        assert!(
            PngDecoderConfig::new()
                .job()
                .with_limits(limits)
                .animation_frame_decoder(Cow::Borrowed(output.data()), &[])
                .is_err()
        );
    }
    let mut decoder = PngDecoderConfig::new()
        .job()
        .animation_frame_decoder(Cow::Borrowed(output.data()), &[])
        .unwrap();
    let frame = decoder.render_next_frame(None).unwrap().unwrap();
    let active = &frame.pixels().format().color();
    match active {
        ColorSpace::Icc { profile, .. } => assert_eq!(profile.as_ref(), icc),
        _ => assert_eq!(active.to_cicp_lossy(), Some(zenpixels::Cicp::DISPLAY_P3)),
    }
    assert_eq!(
        decoder.info().source_color.icc_profile.as_deref(),
        Some(icc)
    );
}

#[test]
fn explicit_exact_timing_retains_native_fraction_and_rejects_before_mutation() {
    let source = pixels();
    let mut encoder = PngEncoderConfig::new()
        .job()
        .animation_frame_encoder()
        .unwrap();
    assert!(
        encoder
            .push_frame_exact(
                source.as_view(),
                FrameDuration::new(1, 65536).unwrap(),
                None
            )
            .is_err()
    );
    encoder
        .push_frame_exact(
            source.as_view(),
            FrameDuration::new(1001, 30000).unwrap(),
            None,
        )
        .unwrap();
    assert_eq!(
        wire_delays(encoder.finish(None).unwrap().data()),
        [(1001, 30000)]
    );
}
