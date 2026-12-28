use std::io::Cursor;
use zencodec::encode::{
    AnimationFrameEncoder as _, ConflictPolicy, CustomCodecParams, CustomParamsError,
    DecodeComplexity, DynEncoderConfig, Effort, EffortError, EncodeDeclaration, EncodeJob as _,
    EncodeParams, EncodeParamsError, Encoder as _, EncoderConfig as _, Fidelity,
    ResolutionAdjustment, ResolutionAxis, RowEncoder as _, enumerate_dyn_operating_points_with,
    enumerate_operating_points_with, select_dyn_encode_params, select_encode_params,
};
use zencodec::estimate::{ComputeEnvironment, ContentClass, ImageCharacteristics};
use zencodec::{CodecSet, ImageFormat, ResourceLimits};
use zenpixels::{PixelFormat, PixelView};
use zenpng::{
    Compression, DowncastFlags, PngCustomParams, PngEncoderConfig, PngMetadata, TextChunk,
};

const WIDTH: u32 = 43;
const HEIGHT: u32 = 17;

fn image() -> ImageCharacteristics {
    ImageCharacteristics::new(WIDTH, HEIGHT, PixelFormat::RGBA8_SRGB)
}

fn rgba() -> Vec<u8> {
    (0..WIDTH * HEIGHT)
        .flat_map(|i| {
            [
                i as u8,
                (i / 256) as u8,
                i.wrapping_mul(97) as u8,
                if i % 7 == 0 { 0 } else { 255 },
            ]
        })
        .collect()
}

fn view(bytes: &[u8]) -> PixelView<'_> {
    PixelView::new(
        bytes,
        WIDTH,
        HEIGHT,
        WIDTH as usize * 4,
        &zenpixels::formats::RGBA8_SRGB,
    )
    .unwrap()
}

fn decode_rgba(data: &[u8]) -> (png::ColorType, Vec<u8>) {
    let mut decoder = png::Decoder::new(Cursor::new(data));
    decoder.set_transformations(
        png::Transformations::normalize_to_color8() | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().unwrap();
    let stored = reader.info().color_type;
    let mut decoded = vec![0; reader.output_buffer_size().unwrap()];
    let output = reader.next_frame(&mut decoded).unwrap();
    assert_eq!(output.color_type, png::ColorType::Rgba);
    decoded.truncate(output.buffer_size());
    (stored, decoded)
}

fn text_chunk(keyword: &str, text: &str) -> TextChunk {
    TextChunk {
        keyword: keyword.into(),
        text: text.into(),
        compressed: false,
    }
}

fn encode(config: PngEncoderConfig, pixels: PixelView<'_>) -> Vec<u8> {
    config
        .job()
        .encoder()
        .unwrap()
        .encode(pixels)
        .unwrap()
        .into_vec()
}

fn rows(config: PngEncoderConfig, pixels: PixelView<'_>) -> Vec<u8> {
    let decl = EncodeDeclaration::new(WIDTH, HEIGHT, PixelFormat::RGBA8_SRGB);
    let mut writer = config.job().row_encoder(&decl).unwrap();
    let mut out = writer.pending_output().to_vec();
    writer.consume_output(out.len());
    writer.push_rows(pixels).unwrap();
    out.extend(writer.finish().unwrap().into_vec());
    out
}

#[test]
fn effort_discovers_real_rungs_and_resolves_geometry() {
    let cfg = PngEncoderConfig::new();
    let support = cfg.supported_efforts();
    assert_eq!(support.native_range(), Some([0, 200]));
    assert_eq!(support.max_fixed(), Some(2.0));
    assert!(support.supports_adaptive());
    assert!(!support.supports_work_budget());
    for step in support.steps() {
        let configured = cfg.clone().try_with_effort(step.effort()).unwrap();
        assert_eq!(configured.effort(), Some(step.effort()));
        let point = configured.try_resolve_operating_point(&image()).unwrap();
        assert_eq!(point.effective_native_effort(), step.native_effort());
        assert!(point.is_exact(), "{step:?}: {point:?}");
    }
    for effort in [
        Effort::Fixed(f32::NAN),
        Effort::Adaptive(-1.0),
        Effort::Fixed(f32::INFINITY),
    ] {
        assert_eq!(
            cfg.clone().try_with_effort(effort).unwrap_err(),
            EffortError::InvalidValue
        );
    }
    for effort in [
        Effort::work(1),
        Effort::work_per_megapixel(1),
        Effort::Fixed(2.01),
        Effort::CodecSpecific(-1),
    ] {
        assert_eq!(
            cfg.clone().try_with_effort(effort).unwrap_err(),
            EffortError::Unsupported
        );
    }
    let base = EncodeParams::new()
        .with_fidelity(Fidelity::Lossless)
        .with_effort(Effort::Adaptive(0.25));
    let point = cfg
        .try_resolve_operating_point_with(&base, &image())
        .unwrap();
    assert_eq!(point.effective_native_effort(), Some(30));
    let large = ImageCharacteristics::new(500, 500, PixelFormat::RGBA8_SRGB);
    let large = cfg.try_resolve_operating_point_with(&base, &large).unwrap();
    assert_eq!(large.effective_native_effort(), Some(13));
    assert!(!point.is_exact());
    let bytes = rgba();
    let actual = encode(base.apply(cfg.clone()).unwrap(), view(&bytes));
    let native = cfg
        .with_compression(Compression::Maniac)
        .with_preserve_transparent_rgb(true);
    assert_eq!(encode(native, view(&bytes)), actual);
    assert_eq!(decode_rgba(&actual).1, bytes);
    let archival = EncodeParams::new()
        .with_fidelity(Fidelity::Lossless)
        .with_effort(Effort::ARCHIVAL);
    let archived = encode(
        PngEncoderConfig::new().try_with_params(&archival).unwrap(),
        view(&bytes),
    );
    let native = PngEncoderConfig::new()
        .with_compression(Compression::Effort(115))
        .with_preserve_transparent_rgb(true);
    assert_eq!(archived, encode(native, view(&bytes)));
    assert_eq!(decode_rgba(&archived).1, bytes);
}

#[test]
fn fastest_changes_the_wire_format_and_folds_stored_aliases() {
    let cfg = PngEncoderConfig::new();
    let options = cfg.supported_decode_complexities();
    assert_eq!(options.len(), 2);
    assert!(options[1].matches(DecodeComplexity::Normal));
    assert!(options[1].matches(DecodeComplexity::Unconstrained));
    assert!(options[0].decode_cost().unwrap() < options[1].decode_cost().unwrap());
    assert!(
        cfg.clone()
            .try_with_decode_complexity(DecodeComplexity::Fast)
            .is_err()
    );

    let params = EncodeParams::new()
        .with_fidelity(Fidelity::Lossless)
        .with_decode_complexity(DecodeComplexity::Fastest)
        .with_prefer_streaming(true);
    let configured = cfg.clone().try_with_params(&params).unwrap();
    assert_eq!(
        configured.decode_complexity(),
        Some(DecodeComplexity::Fastest)
    );
    assert_eq!(configured.supported_efforts().native_range(), Some([0, 0]));
    assert_eq!(configured.supported_decode_complexities().len(), 1);
    let bytes = rgba();
    let data = encode(configured.clone(), view(&bytes));
    assert_eq!(rows(configured.clone(), view(&bytes)), data);
    let mut decoder = png::Decoder::new(Cursor::new(&data));
    decoder.set_transformations(png::Transformations::IDENTITY);
    assert_eq!(
        decoder.read_info().unwrap().info().color_type,
        png::ColorType::Rgba
    );
    let idat = data.windows(4).position(|tag| tag == b"IDAT").unwrap() + 4;
    assert_eq!(
        (data[idat + 2] >> 1) & 3,
        0,
        "first DEFLATE block is stored"
    );
    let mut filtered = Vec::new();
    std::io::Read::read_to_end(
        &mut flate2::read::ZlibDecoder::new(&data[idat..]),
        &mut filtered,
    )
    .unwrap();
    assert_eq!(filtered.len(), HEIGHT as usize * (WIDTH as usize * 4 + 1));
    let (filtered_rows, remainder) = filtered.as_chunks::<{ WIDTH as usize * 4 + 1 }>();
    assert!(remainder.is_empty());
    assert!(filtered_rows.iter().all(|row| row[0] == 0));
    assert_eq!(decode_rgba(&data).1, bytes);

    let point = cfg
        .try_resolve_operating_point_with(&params, &image())
        .unwrap();
    assert!(point.is_exact());
    assert_eq!(point.effective_decode_level(), Some(0));
    assert_eq!(
        point.requested_decode_complexity(),
        Some(DecodeComplexity::Fastest)
    );
    assert_eq!(point.effective_effort(), Some(Effort::CodecSpecific(0)));
    let normal = cfg
        .try_resolve_operating_point_with(
            &params
                .clone()
                .with_decode_complexity(DecodeComplexity::Normal),
            &image(),
        )
        .unwrap();
    assert!(!point.collapses_with(&normal));
    assert!(point.relative_file_size().unwrap() > normal.relative_file_size().unwrap());
    let stored_alias = cfg
        .try_resolve_operating_point_with(
            &params
                .clone()
                .with_effort(Effort::FASTEST)
                .with_decode_complexity(DecodeComplexity::Unconstrained),
            &image(),
        )
        .unwrap();
    assert!(point.collapses_with(&stored_alias));
    let graphic = image().with_content_class(ContentClass::Graphic);
    let photo = image().with_content_class(ContentClass::Photo);
    assert!(
        configured
            .try_resolve_operating_point(&graphic)
            .unwrap()
            .relative_file_size()
            .unwrap()
            > configured
                .try_resolve_operating_point(&photo)
                .unwrap()
                .relative_file_size()
                .unwrap()
    );
}

#[derive(Debug, PartialEq, Eq)]
struct Foreign;

impl CustomCodecParams for Foreign {
    fn format(&self) -> ImageFormat {
        ImageFormat::Unknown
    }

    fn dyn_eq(&self, other: &dyn CustomCodecParams) -> bool {
        zencodec::encode::custom_params_eq(self, other)
    }
}

#[test]
fn policy_handles_native_pins_foreign_payloads_and_alpha() {
    let config = PngEncoderConfig::new();
    let custom = PngCustomParams::new().with_compression(Compression::Fast);
    let conflict = EncodeParams::new()
        .with_effort(Effort::BALANCED)
        .with_custom(custom.clone());
    assert!(matches!(
        config.try_resolve_operating_point_with(&conflict, &image()),
        Err(EncodeParamsError::Custom(CustomParamsError::Conflict {
            axis: ResolutionAxis::Effort,
            ..
        }))
    ));
    for (policy, native) in [
        (ConflictPolicy::PreferStandard, 13),
        (ConflictPolicy::PreferCustom, 7),
        (ConflictPolicy::SnapToSupported, 13),
    ] {
        let params = conflict.clone().with_conflict_policy(policy);
        let point = config
            .try_resolve_operating_point_with(&params, &image())
            .unwrap();
        assert_eq!(point.effective_native_effort(), Some(native));
        assert_eq!(
            point
                .resolved_custom_as::<PngCustomParams>()
                .unwrap()
                .compression()
                .unwrap()
                .effort(),
            native as u32
        );
        assert!(point.adjustments().iter().any(|adj| match adj {
            ResolutionAdjustment::StandardOverridden {
                axis: ResolutionAxis::Effort,
                ..
            } => policy == ConflictPolicy::PreferCustom,
            ResolutionAdjustment::CustomOverridden {
                axis: ResolutionAxis::Effort,
                ..
            } => policy != ConflictPolicy::PreferCustom,
            _ => false,
        }));
        let replay = point.apply_to_params(&params);
        let replayed = config
            .try_resolve_operating_point_with(&replay, &image())
            .unwrap();
        assert!(point.collapses_with(&replayed));
    }
    let pinned = config.clone().with_compression(Compression::Fast);
    let fastest = EncodeParams::new().with_decode_complexity(DecodeComplexity::Fastest);
    assert!(matches!(
        pinned.clone().try_with_params(&fastest),
        Err(EncodeParamsError::Custom(CustomParamsError::Conflict {
            axis: ResolutionAxis::DecodeComplexity,
            ..
        }))
    ));
    let snapped = EncodeParams::new()
        .with_effort(Effort::CodecSpecific(1000))
        .with_decode_complexity(DecodeComplexity::Fast)
        .with_conflict_policy(ConflictPolicy::SnapToSupported);
    let point = config
        .try_resolve_operating_point_with(&snapped, &image())
        .unwrap();
    assert_eq!(point.effective_native_effort(), Some(200));
    assert_eq!(
        point.requested_decode_complexity(),
        Some(DecodeComplexity::Fast)
    );
    assert_eq!(point.adjustments().len(), 2);

    let foreign = EncodeParams::new().with_custom(Foreign);
    let alpha = EncodeParams::new().with_alpha_quality(80.0);
    for policy in [
        ConflictPolicy::Strict,
        ConflictPolicy::PreferCustom,
        ConflictPolicy::PreferStandard,
        ConflictPolicy::SnapToSupported,
    ] {
        let found = config.try_resolve_operating_point_with(
            &foreign.clone().with_conflict_policy(policy),
            &image(),
        );
        if matches!(
            policy,
            ConflictPolicy::Strict | ConflictPolicy::PreferCustom
        ) {
            assert!(matches!(
                found,
                Err(EncodeParamsError::Custom(
                    CustomParamsError::ForeignType { .. }
                ))
            ));
        } else {
            assert!(matches!(
                found.unwrap().adjustments(),
                [ResolutionAdjustment::IgnoredForeignCustom { .. }]
            ));
        }
        let found = config.try_resolve_operating_point_with(
            &alpha.clone().with_conflict_policy(policy),
            &image(),
        );
        if policy == ConflictPolicy::Strict {
            assert!(matches!(
                found,
                Err(EncodeParamsError::UnsupportedKnob {
                    axis: ResolutionAxis::AlphaQuality,
                    ..
                })
            ));
        } else {
            assert!(matches!(
                found.unwrap().adjustments(),
                [ResolutionAdjustment::IgnoredUnsupported {
                    axis: ResolutionAxis::AlphaQuality,
                    ..
                }]
            ));
        }
    }
    let invalid = alpha
        .with_alpha_quality(f32::NAN)
        .with_conflict_policy(ConflictPolicy::SnapToSupported);
    assert!(matches!(
        config.try_with_params(&invalid),
        Err(EncodeParamsError::InvalidValue {
            axis: ResolutionAxis::AlphaQuality,
            ..
        })
    ));
}

#[test]
fn fingerprints_replay_into_real_one_shot_and_row_jobs() {
    let config = PngEncoderConfig::new();
    let bytes = rgba();
    let pixels = view(&bytes);
    let params = EncodeParams::new()
        .with_fidelity(Fidelity::Lossless)
        .with_effort(Effort::Fixed(0.51))
        .with_custom(
            PngCustomParams::new()
                .with_downcast(DowncastFlags::none())
                .with_decode_segments(1)
                .with_text_chunks(vec![text_chunk("Caption", "one")]),
        );
    let point = config
        .try_resolve_operating_point_with(&params, &image())
        .unwrap();
    assert!(!point.is_exact());
    assert_eq!(point.effective_fidelity(), Some(Fidelity::Lossless));
    let replay = point.apply_to_params(&params);
    let replayed = config
        .try_resolve_operating_point_with(&replay, &image())
        .unwrap();
    assert!(point.collapses_with(&replayed));
    assert!(replayed.is_exact());
    let actual = encode(
        config.clone().try_with_params(&params).unwrap(),
        pixels.clone(),
    );
    let dynamic = config
        .dyn_job_with(&replay)
        .unwrap()
        .into_encoder()
        .unwrap()
        .encode(pixels.clone())
        .unwrap();
    assert_eq!(actual, dynamic.data());
    assert_eq!(decode_rgba(&actual).1, bytes);
    assert!(actual.windows(11).any(|win| win == b"Caption\0one"));
    let via_rows = rows(
        config.clone().try_with_params(&replay).unwrap(),
        pixels.clone(),
    );
    assert_eq!(
        via_rows,
        rows(config.clone().try_with_params(&params).unwrap(), pixels)
    );
    let distinct = params
        .with_custom(PngCustomParams::new().with_text_chunks(vec![text_chunk("Caption", "two")]));
    assert!(
        !point.collapses_with(
            &config
                .try_resolve_operating_point_with(&distinct, &image())
                .unwrap()
        )
    );
    let different_hdr = config
        .clone()
        .with_png_metadata(PngMetadata::new().with_content_light_level_raw(Some([1000, 100])));
    assert!(
        !point.collapses_with(
            &different_hdr
                .try_resolve_operating_point_with(&replay, &image())
                .unwrap()
        )
    );
}

#[test]
fn concrete_erased_and_registry_selection_agree() {
    let config = PngEncoderConfig::new();
    let image = image();
    let compute = ComputeEnvironment::conservative();
    let decl = EncodeDeclaration::new(WIDTH, HEIGHT, PixelFormat::RGBA8_SRGB);
    let fidelity = EncodeParams::new().with_fidelity(Fidelity::Lossless);
    let concrete =
        enumerate_operating_points_with(&config, &fidelity, &image, &compute, None, Some(&decl))
            .unwrap();
    let erased = enumerate_dyn_operating_points_with(
        &config,
        &fidelity,
        &image,
        &compute,
        None,
        Some(&decl),
    )
    .unwrap();
    assert!(concrete.len() >= 10);
    assert_eq!(concrete.len(), erased.len());
    for (a, b) in concrete.iter().zip(&erased) {
        assert_eq!(a.operating_point(), b.operating_point());
        assert_eq!(a.collapsed_pairs(), b.collapsed_pairs());
        assert_eq!(a.estimate(), b.estimate());
    }
    let raw = concrete
        .iter()
        .find(|p| p.operating_point().effective_native_effort() == Some(0))
        .unwrap();
    assert_eq!(raw.decode_complexity(), DecodeComplexity::Fastest);
    let preferences = [
        fidelity.clone().with_effort(Effort::work(1)),
        fidelity.clone().with_alpha_quality(85.0),
        fidelity.with_effort(Effort::CodecSpecific(2)),
    ];
    let concrete = select_encode_params(
        &config,
        &preferences,
        &image,
        &compute,
        Some(&ResourceLimits::none()),
        Some(&decl),
    )
    .unwrap();
    let erased =
        select_dyn_encode_params(&config, &preferences, &image, &compute, None, Some(&decl))
            .unwrap();
    assert_eq!(concrete.index(), 2);
    assert_eq!(concrete.index(), erased.index());
    assert_eq!(concrete.operating_point(), erased.operating_point());
    assert_eq!(concrete.prior_rejections().len(), 2);
    for (a, b) in concrete
        .prior_rejections()
        .iter()
        .zip(erased.prior_rejections())
    {
        assert_eq!(a.index, b.index);
        assert_eq!(a.stage, b.stage);
        assert_eq!(a.reason.to_string(), b.reason.to_string());
    }
    let bytes = rgba();
    let pixels = view(&bytes);
    let codecs = CodecSet::new().with_encoder(config.clone());
    let selected = &preferences[concrete.index()];
    let registered = codecs
        .encode_with_params(ImageFormat::Png, selected, pixels.clone())
        .unwrap();
    let picked = codecs
        .encode_job_from(erased.configured().unwrap(), None)
        .unwrap()
        .into_encoder()
        .unwrap()
        .encode(pixels.clone())
        .unwrap();
    assert_eq!(registered.data(), picked.data());
    assert_eq!(registered.data(), encode(concrete.into_config(), pixels));
    assert_eq!(decode_rgba(registered.data()).1, bytes);
}

#[test]
fn strict_lossless_preserves_hidden_rgb_and_rejects_lossy_custom_flags() {
    let config = PngEncoderConfig::new();
    let bytes = rgba();
    let pixels = view(&bytes);
    let base = EncodeParams::new().with_fidelity(Fidelity::Lossless);
    let lossy = base.clone().with_custom(
        PngCustomParams::new()
            .with_near_lossless_bits(3)
            .with_preserve_transparent_rgb(false),
    );
    assert!(matches!(
        config.clone().try_with_params(&lossy),
        Err(EncodeParamsError::Custom(CustomParamsError::Conflict {
            axis: ResolutionAxis::Fidelity,
            ..
        }))
    ));
    let strict = config.clone().try_with_params(&base).unwrap();
    let encoded = encode(strict.clone(), pixels.clone());
    assert_eq!(decode_rgba(&encoded).1, bytes);
    assert_eq!(decode_rgba(&rows(strict, pixels.clone())).1, bytes);
    let standard = lossy
        .clone()
        .with_conflict_policy(ConflictPolicy::PreferStandard);
    let snapped = config
        .try_resolve_operating_point_with(&standard, &image())
        .unwrap();
    assert!(matches!(
        snapped.adjustments(),
        [
            ResolutionAdjustment::CustomOverridden {
                field: "near_lossless_bits",
                ..
            },
            ResolutionAdjustment::CustomOverridden {
                field: "preserve_transparent_rgb",
                ..
            }
        ]
    ));
    assert_eq!(
        encoded,
        encode(
            config.clone().try_with_params(&standard).unwrap(),
            pixels.clone()
        )
    );
    let custom = lossy.with_conflict_policy(ConflictPolicy::PreferCustom);
    assert_ne!(
        decode_rgba(&encode(config.try_with_params(&custom).unwrap(), pixels)).1,
        bytes
    );
}

#[cfg(feature = "quantize")]
#[test]
fn lossy_palette_is_opt_in_and_matches_between_still_and_rows() {
    let config = PngEncoderConfig::new();
    let data: Vec<_> = (0..WIDTH * HEIGHT)
        .flat_map(|i| [i as u8, (i / 256) as u8, (i as u8).wrapping_mul(3), 255])
        .collect();
    let params = EncodeParams::new().with_fidelity(Fidelity::codec_quality(0.0));
    let point = config
        .try_resolve_operating_point_with(&params, &image())
        .unwrap();
    assert_eq!(
        point.effective_fidelity(),
        Some(Fidelity::codec_quality(0.0))
    );
    let lossy = config
        .clone()
        .try_with_params(&point.apply_to_params(&params))
        .unwrap();
    let data1 = encode(lossy.clone(), view(&data));
    let data2 = rows(lossy, view(&data));
    assert_eq!(data1, data2);
    let (stored, decoded) = decode_rgba(&data1);
    assert_eq!(stored, png::ColorType::Indexed);
    assert_ne!(decoded, data);
    let wrong_depth = ImageCharacteristics::new(WIDTH, HEIGHT, PixelFormat::RGBA16_SRGB);
    assert!(
        config
            .try_resolve_operating_point_with(&params, &wrong_depth)
            .is_err()
    );
}

#[cfg(feature = "quantize")]
#[test]
fn lossy_palette_accepts_rgb8_and_matches_between_still_and_rows() {
    let config = PngEncoderConfig::new();
    let data: Vec<_> = (0..WIDTH * HEIGHT)
        .flat_map(|i| [i as u8, (i / 256) as u8, (i as u8).wrapping_mul(3)])
        .collect();
    let rgb_fmt = PixelFormat::RGB8_SRGB;
    let rgb_view = PixelView::new(&data, WIDTH, HEIGHT, WIDTH as usize * 3, &rgb_fmt).unwrap();
    let rgb_image = ImageCharacteristics::new(WIDTH, HEIGHT, PixelFormat::RGB8_SRGB);
    let params = EncodeParams::new().with_fidelity(Fidelity::codec_quality(80.0));
    let point = config
        .try_resolve_operating_point_with(&params, &rgb_image)
        .unwrap();
    assert_eq!(
        point.effective_fidelity(),
        Some(Fidelity::codec_quality(80.0))
    );
    let lossy = config
        .clone()
        .try_with_params(&point.apply_to_params(&params))
        .unwrap();
    let data1 = encode(lossy.clone(), rgb_view.clone());
    let decl = EncodeDeclaration::new(WIDTH, HEIGHT, PixelFormat::RGB8_SRGB);
    let mut row_enc = lossy.job().row_encoder(&decl).unwrap();
    let mut data2 = row_enc.pending_output().to_vec();
    row_enc.consume_output(data2.len());
    row_enc.push_rows(rgb_view).unwrap();
    data2.extend(row_enc.finish().unwrap().into_vec());
    assert_eq!(data1, data2);
    let (_, decoded) = decode_rgba(&data1);
    assert_eq!(decoded.len(), (WIDTH * HEIGHT * 4) as usize);
}

#[cfg(not(feature = "quantize"))]
#[test]
fn checked_lossy_fidelity_requires_a_quality_metrics_backend() {
    let params = EncodeParams::new().with_fidelity(Fidelity::codec_quality(75.0));
    assert!(matches!(
        PngEncoderConfig::new().try_with_params(&params),
        Err(EncodeParamsError::Fidelity(_))
    ));
}

#[test]
fn adaptive_animation_resolves_on_the_total_pixel_count() {
    // Two frames move this input from the 500 kpx rung to the 1 MP rung.
    let (width, height) = (1000, 500);
    let format = PixelFormat::RGB8_SRGB;
    let image = ImageCharacteristics::new(width, height, format.clone()).with_frame_count(2);
    let template = PngEncoderConfig::new();
    let params = EncodeParams::new()
        .with_effort(Effort::Adaptive(0.0))
        .with_fidelity(Fidelity::Lossless);
    let point = template
        .try_resolve_operating_point_with(&params, &image)
        .unwrap();
    assert_eq!(point.effective_native_effort(), Some(0));

    let mut data = vec![128u8; width as usize * height as usize * 3];
    let write = |config: PngEncoderConfig, count, data: &mut [u8]| {
        let mut enc = config.job().animation_frame_encoder().unwrap();
        enc.begin(width, height, format.clone(), count).unwrap();
        enc.push_frame(
            PixelView::new(data, width, height, width as usize * 3, &format).unwrap(),
            zencodec::animation::FrameDuration::from_millis(100),
            None,
        )
        .unwrap();
        data[0] = 89;
        enc.push_frame(
            PixelView::new(data, width, height, width as usize * 3, &format).unwrap(),
            zencodec::animation::FrameDuration::from_millis(100),
            None,
        )
        .unwrap();
        data[0] = 128;
        enc.finish(None).unwrap().into_vec()
    };
    let adaptive = template.clone().try_with_params(&params).unwrap();
    let frozen = template
        .try_with_params(&point.apply_to_params(&params))
        .unwrap();
    let streamed = write(adaptive.clone(), Some(2), &mut data);
    assert_eq!(streamed, write(adaptive, None, &mut data));
    assert_eq!(streamed, write(frozen, Some(2), &mut data));
    let mut reader = png::Decoder::new(Cursor::new(streamed))
        .read_info()
        .unwrap();
    let mut decoded = vec![0; reader.output_buffer_size().unwrap()];
    let first = reader.next_frame(&mut decoded).unwrap();
    assert_eq!(first.color_type, png::ColorType::Rgb);
    assert_eq!(decoded, data);
    let second = reader.next_frame(&mut decoded).unwrap();
    assert_eq!(second.buffer_size(), 3);
    assert_eq!(&decoded[..3], &[89, 128, 128]);
}

#[test]
fn stored_deflate_cannot_be_recompressed_by_a_native_idot_hint() {
    let (width, height) = (1024, 768);
    let format = PixelFormat::RGB8_SRGB;
    let image = ImageCharacteristics::new(width, height, format.clone());
    let config = PngEncoderConfig::new();
    let custom = PngCustomParams::new()
        .with_downcast(DowncastFlags::none())
        .with_decode_segments(2);
    let params = EncodeParams::new().with_custom(custom);
    let fastest = params
        .clone()
        .with_decode_complexity(DecodeComplexity::Fastest);
    assert!(matches!(
        config.clone().try_with_params(&fastest),
        Err(EncodeParamsError::Custom(CustomParamsError::Conflict {
            axis: ResolutionAxis::DecodeComplexity,
            ..
        }))
    ));
    let stored = params.with_effort(Effort::FASTEST);
    let point = config
        .try_resolve_operating_point_with(&stored, &image)
        .unwrap();
    assert!(matches!(
        point.adjustments(),
        [ResolutionAdjustment::IgnoredUnsupported {
            axis: ResolutionAxis::Custom,
            ..
        }]
    ));
    assert_eq!(
        point
            .resolved_custom_as::<PngCustomParams>()
            .unwrap()
            .decode_segments(),
        Some(0)
    );
    let data = vec![87; width as usize * height as usize * 3];
    let pixels = PixelView::new(&data, width, height, width as usize * 3, &format).unwrap();
    let actual = encode(
        config.clone().try_with_params(&stored).unwrap(),
        pixels.clone(),
    );
    let replay = encode(
        config
            .try_with_params(&point.apply_to_params(&stored))
            .unwrap(),
        pixels,
    );
    assert_eq!(actual, replay);
    assert!(!actual.windows(4).any(|tag| tag == b"iDOT"));
    let idat = actual.windows(4).position(|tag| tag == b"IDAT").unwrap() + 4;
    assert_eq!((actual[idat + 2] >> 1) & 3, 0);
    let mut reader = png::Decoder::new(Cursor::new(actual)).read_info().unwrap();
    let mut decoded = vec![0; reader.output_buffer_size().unwrap()];
    reader.next_frame(&mut decoded).unwrap();
    assert_eq!(decoded, data);
}

#[cfg(feature = "quantize")]
#[test]
fn checked_palette_preserves_linear_input_in_still_and_rows() {
    let config = PngEncoderConfig::new()
        .try_with_params(&EncodeParams::new().with_fidelity(Fidelity::codec_quality(0.0)))
        .unwrap();
    let format = PixelFormat::RGBA8_SRGB
        .with_transfer(zenpixels::Transfer::Linear)
        .unwrap();
    let bytes: Vec<_> = (0..WIDTH * HEIGHT)
        .flat_map(|i| [i as u8, (i / 256) as u8, (i as u8).wrapping_mul(3), 255])
        .collect();
    let input = PixelView::from_bytes(&bytes, WIDTH, HEIGHT, &format).unwrap();
    let still = encode(config.clone(), input.reborrow());
    let decl = EncodeDeclaration::new(WIDTH, HEIGHT, format.clone());
    let mut writer = config.job().row_encoder(&decl).unwrap();
    let mut streamed = writer.pending_output().to_vec();
    writer.consume_output(streamed.len());
    writer.push_rows(input).unwrap();
    streamed.extend(writer.finish().unwrap().into_vec());
    assert_eq!(still, streamed);
    let (stored, decoded) = decode_rgba(&still);
    assert_ne!(stored, png::ColorType::Indexed);
    assert_eq!(decoded, bytes);
    let native = zenpng::PngDecoderConfig::strict()
        .decode_request()
        .decode(&still)
        .unwrap();
    assert_eq!(native.info.cicp.unwrap().transfer_characteristics, 8);
}

#[cfg(feature = "quantize")]
#[test]
fn checked_palette_keeps_hdr_samples_and_metadata_in_still_and_rows() {
    let config = PngEncoderConfig::new()
        .try_with_params(&EncodeParams::new().with_fidelity(Fidelity::codec_quality(0.0)))
        .unwrap();
    let bytes: Vec<_> = (0..WIDTH * HEIGHT)
        .flat_map(|i| [i as u8, (i / 256) as u8, (i as u8).wrapping_mul(3), 255])
        .collect();
    let light = zenpixels::hdr::ContentLightLevel::new(1000, 250);
    let input = view(&bytes).with_hdr(zenpixels::HdrMetadata::new(Some(light), None));
    let still = encode(config.clone(), input.reborrow());
    let streamed = rows(config, input);
    for png in [&still, &streamed] {
        let (stored, decoded) = decode_rgba(png);
        assert_ne!(stored, png::ColorType::Indexed);
        assert_eq!(decoded, bytes);
        let native = zenpng::PngDecoderConfig::strict()
            .decode_request()
            .decode(png)
            .unwrap();
        assert_eq!(native.info.content_light_level, Some(light));
    }
    assert_eq!(still, streamed);
}
