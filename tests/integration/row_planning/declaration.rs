use super::*;
use zencodec::decode::RowMetadata;
use zenpixels::{
    Cicp, ColorOrigin, ExactDepth, HdrMetadata, SampleClaims, SampleType, SignalRange,
    hdr::ContentLightLevel,
};

fn light(max: u16) -> HdrMetadata {
    HdrMetadata::new(Some(ContentLightLevel::new(max, 250)), None)
}
fn stored() -> PngEncoderConfig {
    PngEncoderConfig::new()
        .with_compression(Compression::None)
        .with_downcast(zenpng::DowncastFlags::none())
}

#[test]
fn declarations_reach_headers_and_palette_selection() {
    let (w, h) = (43, 17);
    let data: Vec<u8> = (0..w * h)
        .flat_map(|i| [i as u8, (i / 256) as u8, (i as u8).wrapping_mul(3), 255])
        .collect();
    let cicp = Cicp::new(1, 13, 0, true);
    let origin = ColorOrigin::from_icc_cicp(None, Some(cicp)).unwrap();
    let plain = PixelView::from_bytes(&data, w, h, PixelFormat::RGBA8_SRGB).unwrap();
    let tagged = plain.reborrow().with_origin(&origin).with_hdr(light(1000));
    let base = EncodeDeclaration::new(w, h, plain.format().clone());
    let declared = base
        .clone()
        .with_pixel_metadata(RowMetadata::from_view(&tagged));
    for (early, cfg) in [
        (false, PngEncoderConfig::new()),
        (true, stored()),
        #[cfg(feature = "quantize")]
        (
            false,
            PngEncoderConfig::new()
                .try_with_params(
                    &zencodec::encode::EncodeParams::new()
                        .with_fidelity(zencodec::encode::Fidelity::codec_quality(0.0)),
                )
                .unwrap(),
        ),
    ] {
        let whole = cfg
            .clone()
            .job()
            .encoder()
            .unwrap()
            .encode(tagged.reborrow())
            .unwrap()
            .into_vec();
        let expected = zenpng::PngDecoderConfig::strict()
            .decode_request()
            .decode(&whole)
            .unwrap();
        assert_eq!(expected.info.cicp, Some(cicp));
        assert_eq!(
            expected.info.content_light_level,
            light(1000).content_light_level
        );
        assert_ne!(expected.info.color_type, zenpng::ColorType::Indexed);
        for (decl, source) in [(&declared, &plain), (&declared, &tagged), (&base, &tagged)] {
            let job = cfg.clone().job();
            let plan = job.plan_encode(decl).unwrap();
            let mut rows = job.row_encoder(decl).unwrap();
            assert_eq!(&plan, rows.plan());
            let mut output = rows.pending_output().to_vec();
            assert_eq!(!output.is_empty(), early);
            if early && decl.pixel_metadata.is_none() {
                assert!(rows.push_rows(source.sub_rows(0, 1).unwrap()).is_err());
                assert_eq!(output, rows.pending_output());
                continue;
            }
            if early {
                for tag in [b"cICP", b"cLLI"] {
                    assert!(output.windows(4).any(|s| s == tag));
                }
            }
            rows.consume_output(output.len());
            rows.push_rows(source.sub_rows(0, 1).unwrap()).unwrap();
            rows.push_rows(source.sub_rows(1, h - 1).unwrap()).unwrap();
            output.extend(rows.finish().unwrap().into_vec());
            let actual = zenpng::PngDecoderConfig::strict()
                .decode_request()
                .decode(&output)
                .unwrap();
            assert_eq!(actual.info.cicp, expected.info.cicp);
            assert_eq!(
                actual.info.content_light_level,
                expected.info.content_light_level
            );
            assert_eq!(actual.info.color_type, expected.info.color_type);
            for y in 0..h {
                assert_eq!(
                    actual.pixels.as_view().row(y),
                    expected.pixels.as_view().row(y)
                );
            }
        }
    }
}

#[test]
fn strips_cannot_change_or_add_image_metadata() {
    let plain = PixelView::from_bytes(&[255; 4], 1, 1, PixelFormat::RGBA8_SRGB).unwrap();
    let origin = ColorOrigin::from_icc_cicp(None, Some(Cicp::new(1, 13, 0, true))).unwrap();
    let other = ColorOrigin::from_icc_cicp(None, Some(Cicp::new(9, 16, 0, true))).unwrap();
    let tagged = plain.reborrow().with_origin(&origin).with_hdr(light(1000));
    for config in [PngEncoderConfig::new(), stored()] {
        for declared in [false, true] {
            let mut decl = EncodeDeclaration::new(1, 2, plain.format().clone());
            if declared {
                decl = decl.with_pixel_metadata(RowMetadata::from_view(&tagged));
            }
            for bad in [
                plain.reborrow().with_hdr(light(900)),
                plain.reborrow().with_origin(&other),
            ] {
                let mut enc = config.clone().job().row_encoder(&decl).unwrap();
                enc.push_rows(plain.reborrow()).unwrap();
                let before = enc.pending_output().to_vec();
                assert!(enc.push_rows(bad).is_err());
                assert_eq!(before, enc.pending_output());
                assert!(enc.push_rows(plain.reborrow()).is_err());
                assert!(enc.finish().is_err());
            }
        }
    }
}

#[test]
fn declared_grid_checked_before_start_and_before_accepting_rows() {
    let exact = ExactDepth::new(SampleType::U16, SignalRange::Full, 8, 16).unwrap();
    let wrong = EncodeDeclaration::new(1, 1, PixelFormat::RGBA8_SRGB).with_exact_depth(exact);
    let decl = EncodeDeclaration::new(1, 1, PixelFormat::RGBA16_SRGB).with_exact_depth(exact);
    let bad = PixelView::from_bytes(
        bytemuck::cast_slice(&[1u16, 0, 0, 65535]),
        1,
        1,
        PixelFormat::RGBA16_SRGB,
    )
    .unwrap();
    let good = PixelView::from_bytes(
        bytemuck::cast_slice(&[257u16, 0, 0, 65535]),
        1,
        1,
        PixelFormat::RGBA16_SRGB,
    )
    .unwrap();
    for config in [PngEncoderConfig::new(), stored()] {
        assert!(config.clone().job().plan_encode(&wrong).is_err());
        assert!(config.clone().job().row_encoder(&wrong).is_err());
        let mut enc = config.clone().job().row_encoder(&decl).unwrap();
        let before = enc.pending_output().to_vec();
        assert!(enc.push_rows(bad.reborrow()).is_err());
        assert_eq!(before, enc.pending_output());
        assert!(enc.push_rows(good.reborrow()).is_err());
        assert!(enc.finish().is_err());
        let mut enc = config.clone().job().row_encoder(&decl).unwrap();
        enc.push_rows(good.reborrow()).unwrap();
        enc.finish().unwrap();
        let claims = SampleClaims::default().with_depth(exact);
        assert!(
            config
                .job()
                .encoder()
                .unwrap()
                .encode(bad.reborrow().with_assumed_claims(claims))
                .is_err()
        );
    }
}

#[test]
fn exact_grid_checks_wide_rows_and_ignores_padding() {
    let w = 8193;
    let stride = w as usize * 4 + 4;
    let mut data = vec![0; stride * 2];
    data[stride - 4] = 11;
    let exact = ExactDepth::new(SampleType::U8, SignalRange::Full, 1, 8).unwrap();
    let decl = EncodeDeclaration::new(w, 2, PixelFormat::RGBA8_SRGB).with_exact_depth(exact);
    let mut rows = stored().job().row_encoder(&decl).unwrap();
    let view = |bytes| PixelView::new(bytes, w, 2, stride, PixelFormat::RGBA8_SRGB).unwrap();
    let mut bad = data.clone();
    bad[stride * 2 - 8] = 1;
    assert!(rows.push_rows(view(&bad)).is_err());
    assert!(rows.finish().is_err());
    let mut rows = stored().job().row_encoder(&decl).unwrap();
    rows.push_rows(view(&data)).unwrap();
    rows.finish().unwrap();
}

#[test]
fn every_mode_requires_the_full_declared_height() {
    for (cfg, w, h) in [
        (PngEncoderConfig::new(), 16, 12),
        (stored(), 16, 12),
        (stored().with_compression(Compression::Effort(1)), 16, 12),
        (stored().with_compression(Compression::Effort(3)), 1024, 600),
    ] {
        let decl = EncodeDeclaration::new(w, h, PixelFormat::RGBA8_SRGB);
        let bytes = vec![255; w as usize * 4 * (h - 1) as usize];
        let mut enc = cfg.job().row_encoder(&decl).unwrap();
        enc.push_rows(PixelView::from_bytes(&bytes, w, h - 1, PixelFormat::RGBA8_SRGB).unwrap())
            .unwrap();
        assert!(
            enc.finish().is_err(),
            "accepted {} rows for height {h}",
            h - 1
        );
    }
}
