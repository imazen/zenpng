//! A colour context is the pixels' own, authoritative description. Forbidding
//! the ICC profile (`embed_icc: false`) never drops a context profile: PNG
//! refuses unless a remaining cICP says the same, whether the profile is
//! alone or repeated as job metadata, on every encoder (one-shot, declared
//! rows, animation frames). A refused row encode has written nothing. Job
//! metadata gets the same refusal (`encode_carrier_policy`); there is no
//! best-effort exception for the legacy setter.
use std::io::Cursor;
use std::sync::Arc;

use zencodec::animation::FrameDuration;
use zencodec::color::{CicpEmission, ColorEmitFields};
use zencodec::encode::{
    AnimationFrameEncoder, EncodeDeclaration, EncodeJob, EncodePolicy, Encoder, EncoderConfig,
    RowEncoder,
};
use zencodec::errors::PolicyKind;
use zencodec::{
    At, CodecError, ColorEmitPolicy, ErrorCategory, IccRetention, Metadata, MetadataPolicy,
};
use zenpixels::{AlphaMode, Cicp, ColorSpace, IccColorSpace, PixelFormat, PixelView};
use zenpixels_convert::icc_profiles::{DISPLAY_P3_V4, SynthesizedIcc};
use zenpng::{DowncastFlags, PngEncoderConfig};

const W: u32 = 7;
const H: u32 = 5;

/// Opaque RGBA (the animation encoder's frame format; still encodes keep it
/// with downcasting off).
fn samples() -> Vec<u8> {
    (0..W * H * 4)
        .map(|i| {
            if i % 4 == 3 {
                255
            } else {
                (i * 37 % 251) as u8
            }
        })
        .collect()
}

#[derive(Clone, Copy, Debug)]
enum Route {
    OneShot,
    Rows,
    Animation,
}

const ROUTES: [Route; 3] = [Route::OneShot, Route::Rows, Route::Animation];

fn encode(
    route: Route,
    meta: Metadata,
    context: Option<ColorSpace>,
    policy: Option<EncodePolicy>,
) -> Result<Vec<u8>, At<CodecError>> {
    let data = samples();
    let spec = PixelFormat::new(
        zenpixels::SampleLayout::RGBA8,
        context.unwrap_or(ColorSpace::SRGB_ALPHA),
    )
    .map_err(|e| CodecError::of(whereat::at!(zenpng::PngError::InvalidBuffer(e.to_string()))))?;
    let pixels = || {
        PixelView::new(&data, W, H, W as usize * 4, &spec).map_err(|e| {
            CodecError::of(whereat::at!(zenpng::PngError::InvalidBuffer(e.to_string())))
        })
    };
    let mut job = PngEncoderConfig::new()
        .with_downcast(DowncastFlags::none())
        .job()
        .with_unfiltered_metadata(zenmeta::metadata::filter(
            &meta,
            &MetadataPolicy::PreserveExact,
        ))
        .with_canvas_size(W, H);
    if let Some(policy) = policy {
        job = job.try_with_policy(policy).unwrap();
    }
    Ok(match route {
        Route::OneShot => job.encoder()?.encode(pixels()?)?.into_vec(),
        Route::Rows => {
            let declaration = EncodeDeclaration::new(W, H, spec.clone());
            let mut encoder = job.row_encoder(&declaration)?;
            encoder.push_rows(pixels()?)?;
            encoder.finish()?.into_vec()
        }
        Route::Animation => {
            let mut encoder = job.animation_frame_encoder()?;
            encoder.push_frame(pixels()?, FrameDuration::from_millis(20), None)?;
            encoder.finish(None)?.into_vec()
        }
    })
}

fn forbid_all_carriers() -> Option<EncodePolicy> {
    Some(
        EncodePolicy::none().with_color(ColorEmitPolicy::Custom(ColorEmitFields::new(
            IccRetention::Drop,
            CicpEmission::Never,
        ))),
    )
}

fn forbid_icc_only() -> Option<EncodePolicy> {
    Some(
        EncodePolicy::none().with_color(ColorEmitPolicy::Custom(ColorEmitFields::new(
            IccRetention::Drop,
            CicpEmission::WhereValidCarrier,
        ))),
    )
}

/// iCCP and cICP (primaries, transfer, matrix, full range).
type Chunks = (Option<Vec<u8>>, Option<(u8, u8, u8, bool)>);

/// The colour chunks as the png crate reads them.
fn chunks(file: &[u8]) -> Chunks {
    let reader = png::Decoder::new(Cursor::new(file)).read_info().unwrap();
    let info = reader.info();
    (
        info.icc_profile.as_ref().map(|icc| icc.to_vec()),
        info.coding_independent_code_points.map(|c| {
            (
                c.color_primaries,
                c.transfer_function,
                c.matrix_coefficients,
                c.is_video_full_range_image,
            )
        }),
    )
}

/// An RGB profile zenpixels cannot identify (identification hashes the bytes
/// after the header): Display P3 with its last byte changed.
fn unidentified() -> Vec<u8> {
    let mut profile = DISPLAY_P3_V4.to_vec();
    let last = profile.len() - 1;
    profile[last] ^= 1;
    assert!(zenpixels::icc::IccIdentification::from_icc(&profile).is_none());
    profile
}

fn with(profile: &[u8], at: usize, bytes: &[u8]) -> Vec<u8> {
    let mut out = profile.to_vec();
    out[at..at + bytes.len()].copy_from_slice(bytes);
    out
}

/// Context profiles: Display P3, an unidentified RGB profile, and bytes lcms
/// 2.17 refused to open as a profile (zenjpeg
/// `benchmarks/icc_fixture_lcms_probe_2026-10-28.txt`), which zenpixels does
/// not identify either.
fn icc_color(profile: &[u8]) -> ColorSpace {
    ColorSpace::Icc {
        profile: Arc::from(profile),
        color_channels: 3,
        alpha: AlphaMode::Straight,
        intent: zenpixels::RenderingIntent::default(),
    }
}

fn context_profiles() -> Vec<(&'static str, Vec<u8>)> {
    let p3 = DISPLAY_P3_V4;
    let truncated = p3[..100].to_vec();
    // The header's colour-space field alone does not make a profile.
    assert_eq!(
        IccColorSpace::from_icc(&truncated),
        Some(IccColorSpace::Rgb)
    );
    vec![
        ("Display P3", p3.to_vec()),
        ("an unidentified profile", unidentified()),
        (
            "21 bytes lcms 2.17 rejects",
            b"fake icc profile data".to_vec(),
        ),
        ("a truncated header lcms 2.17 rejects", truncated),
        ("no acsp signature", with(p3, 36, b"xxxx")),
        (
            "a tag table past the end",
            with(p3, 128, &30u32.to_be_bytes()),
        ),
    ]
}

#[test]
fn forbidding_a_colour_context_profile_refuses() {
    for route in ROUTES {
        for (what, profile) in context_profiles() {
            let context = Some(icc_color(&profile));
            let alone = encode(
                route,
                Metadata::none(),
                context.clone(),
                forbid_all_carriers(),
            );
            assert!(alone.is_err(), "{route:?}, {what}: dropped the context");
            let repeated = Metadata::none().with_icc(profile.clone());
            let both = encode(route, repeated, context, forbid_all_carriers());
            assert!(
                both.is_err(),
                "{route:?}, {what}: dropped the context repeated as metadata"
            );
        }
        // Complete RGB profiles reach the carrier decision: policy refusals.
        for profile in [DISPLAY_P3_V4.to_vec(), unidentified()] {
            let context = Some(icc_color(&profile));
            let error =
                encode(route, Metadata::none(), context, forbid_all_carriers()).unwrap_err();
            assert_eq!(
                error.error().category(),
                ErrorCategory::Policy(PolicyKind::Encode),
                "{route:?}: {error}"
            );
        }
    }
}

#[test]
fn a_context_cicp_carries_the_colour_when_the_profile_is_forbidden() {
    for route in ROUTES {
        let context = Some(ColorSpace::DISPLAY_P3_ALPHA);
        let file = encode(route, Metadata::none(), context, forbid_icc_only())
            .unwrap_or_else(|error| panic!("{route:?}: {error}"));
        assert_eq!(chunks(&file), (None, Some((12, 13, 0, true))), "{route:?}");
    }
}

/// A job colour description that contradicts an explicit context is a stale
/// carrier (a profile kept after a conversion): every encoder refuses it, as
/// the still encoders' colour binding does. Agreement keeps the job carrier.
fn rec2020_icc() -> Vec<u8> {
    match SynthesizedIcc::for_cicp(Cicp::new(9, 1, 0, true)) {
        SynthesizedIcc::Profile(bytes) => bytes.into_owned(),
        other => panic!("BT.2020/BT.709 ICC must synthesize: {other:?}"),
    }
}

#[test]
fn a_context_contradicting_the_job_colour_refuses_on_every_encoder() {
    let p3 = || Some(icc_color(DISPLAY_P3_V4));
    let rec2020 = rec2020_icc();
    for route in ROUTES {
        for (what, meta) in [
            (
                "a Rec. 2020 profile",
                Metadata::none().with_icc(rec2020.as_slice()),
            ),
            ("sRGB code points", Metadata::none().with_cicp(Cicp::SRGB)),
        ] {
            assert!(
                encode(route, meta, p3(), None).is_err(),
                "{route:?}, {what}: wrote a carrier the context contradicts"
            );
        }
        let agreeing = Metadata::none().with_icc(DISPLAY_P3_V4);
        let file = encode(route, agreeing, p3(), None)
            .unwrap_or_else(|error| panic!("{route:?}: {error}"));
        assert_eq!(chunks(&file).0.as_deref(), Some(DISPLAY_P3_V4), "{route:?}");
    }
}
