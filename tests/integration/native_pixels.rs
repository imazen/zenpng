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
    let view = imgref::ImgRef::new(&pixels, 257, 1);
    let q = ZenquantQuantizer::new().with_max_colors(1);
    let cfg = ApngEncodeConfig::default();
    let frames = [ApngFrameInput::new(bytemuck::cast_slice(&pixels), 1, 10)];
    let params = ApngEncodeParams {
        frames: &frames,
        canvas_width: 257,
        canvas_height: 1,
        config: &cfg,
        quantizer: &q,
        metadata: None,
        cancel: &Stop,
        deadline: &Stop,
    };
    let gate = QualityGate::MaxDeltaE(0.01);
    for err in [
        encode_indexed(view, &cfg.encode, &q, None, &Stop, &Stop).unwrap_err(),
        encode_auto(view, &cfg.encode, &q, gate, None, &Stop, &Stop).unwrap_err(),
        encode_apng_indexed(&params).unwrap_err(),
        encode_apng_auto(&params, gate).unwrap_err(),
    ] {
        assert!(matches!(
            err.error(),
            PngError::Quantize(zenquant::QuantizeError::InvalidMaxColors(1))
        ));
        let err = zencodec::CodecError::of(err);
        assert_eq!(err.crate_info().unwrap().name(), "zenquant");
        let files: Vec<_> = err
            .frames()
            .filter_map(|f| f.location())
            .map(|loc| loc.file())
            .collect();
        assert!(files[0].ends_with("lib.rs"), "{files:?}");
        assert!(files[files.len() - 2].ends_with("quantize.rs"), "{files:?}");
        assert!(files.last().unwrap().ends_with("indexed.rs"), "{files:?}");
    }
}
