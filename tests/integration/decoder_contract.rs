use enough::Unstoppable;
use zenpng::{PngDecoderConfig, PngWarning, decode};

fn chunk(tag: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&(data.len() as u32).to_be_bytes());
    bytes.extend_from_slice(tag);
    bytes.extend_from_slice(data);
    let crc = zenflate::crc32(zenflate::crc32(0, tag), data);
    bytes.extend_from_slice(&crc.to_be_bytes());
    bytes
}

fn png_prefix() -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend(chunk(b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]));
    png
}

fn idat() -> Vec<u8> {
    use zenflate::{CompressionLevel, Compressor};
    let mut zlib = [0; 64];
    let n = Compressor::new(CompressionLevel::fastest())
        .zlib_compress(&[0, 0x23, 0x52, 0x79], &mut zlib, Unstoppable)
        .unwrap();
    chunk(b"IDAT", &zlib[..n])
}

#[test]
fn job_preflight_and_decode_share_the_crc_policy() {
    use zencodec::decode::{Decode, DecodeJob, DecodePolicy, DecoderConfig};

    let mut png = png_prefix();
    let mut data = idat();
    let end = data.last_mut().unwrap();
    *end ^= 1;
    png.extend(data);
    png.extend(chunk(b"IEND", &[]));

    let native = decode(&png).unwrap();
    let job = PngDecoderConfig::new().decode(&png).unwrap();
    assert_eq!(job.into_buffer().row(0), native.pixels.row(0));
    assert!(
        PngDecoderConfig::strict()
            .decode_request()
            .decode(&png)
            .is_err()
    );
    let strict = PngDecoderConfig::new()
        .job()
        .try_with_policy(DecodePolicy::none().with_strict(true))
        .unwrap();
    assert!(
        strict
            .decoder(png.as_slice().into(), &[])
            .unwrap()
            .decode()
            .is_err()
    );
}

#[test]
fn iend_terminates_probe_and_decode() {
    let mut png = png_prefix();
    png.extend(chunk(b"IEND", &[]));
    png.extend(idat());
    png.extend(chunk(b"tEXt", b"Software\0after end"));
    png.extend(chunk(b"IEND", &[]));

    let probe = zenpng::detect::probe(&png).unwrap();
    assert_eq!(probe.compressed_data_size, 0);
    assert!(probe.creating_tool.is_none());
    assert!(decode(&png).is_err());
    assert!(PngDecoderConfig::new().decode(&png).is_err());
}

#[test]
fn icc_parse_errors_and_text_metadata_are_observable() {
    let mut png = png_prefix();
    png.extend(chunk(b"iCCP", b"profile\0\0invalid"));
    png.extend(chunk(b"tEXt", b"Software\0caf\xe9"));
    png.extend(idat());
    png.extend(chunk(b"IEND", &[]));

    let decoded = PngDecoderConfig::strict()
        .decode_request()
        .decode(&png)
        .unwrap();
    assert!(decoded.info.icc_profile.is_none());
    assert!(decoded.warnings.contains(&PngWarning::InvalidIccProfile));
    assert_eq!(decoded.info.creating_tool.as_deref(), Some("café"));
    assert_eq!(
        zenpng::detect::probe(&png).unwrap().creating_tool,
        decoded.info.creating_tool
    );
    let job = PngDecoderConfig::new().decode(&png).unwrap();
    assert!(
        job.extras::<Vec<PngWarning>>()
            .unwrap()
            .contains(&PngWarning::InvalidIccProfile)
    );
}

#[test]
fn rgba8_convenience_and_source_color_details() {
    let mut png = png_prefix();
    let chrm = [31270u32, 32900, 68000, 32000, 26500, 69000, 15000, 6000];
    let chrm: Vec<_> = chrm.into_iter().flat_map(u32::to_be_bytes).collect();
    png.extend(chunk(b"cHRM", &chrm));
    png.extend(chunk(b"gAMA", &45_455u32.to_be_bytes()));
    png.extend(idat());
    png.extend(chunk(b"IEND", &[]));
    let probe = zenpng::detect::probe(&png).unwrap();
    assert_eq!(probe.source_gamma, Some(45_455));
    assert_eq!(probe.chromaticities.unwrap().red_x, 68_000);
    let rgba = PngDecoderConfig::default()
        .decode_request()
        .decode_rgba8(&png)
        .unwrap()
        .into_imgvec::<rgb::Rgba<u8>>()
        .unwrap();
    assert_eq!((rgba.width(), rgba.height()), (1, 1));
    assert_eq!(rgba.buf()[0].a, 255);

    let mut srgb = png_prefix();
    srgb.extend(chunk(b"sRGB", &[0]));
    srgb.extend(idat());
    srgb.extend(chunk(b"IEND", &[]));
    let srgb_rgba = PngDecoderConfig::default()
        .decode_request()
        .decode_rgba8(&srgb)
        .unwrap()
        .into_imgvec::<rgb::Rgba<u8>>()
        .unwrap();
    assert_eq!(srgb_rgba.buf()[0], rgb::Rgba::new(0x23, 0x52, 0x79, 255));
    assert_ne!(rgba.buf(), srgb_rgba.buf(), "P3 source should be converted");
}

#[test]
fn malformed_deflate_after_rows_fails_on_either_side_of_read_ahead() {
    for extra_blocks in [0, 8] {
        let mut zlib = vec![0x78, 0x01, 0, 4, 0, 0xfb, 0xff, 0, 0x23, 0x52, 0x79];
        for _ in 0..extra_blocks {
            zlib.extend([0, 0xff, 0xff, 0, 0]);
            zlib.resize(zlib.len() + 65_535, 0);
        }
        // Reserved DEFLATE block type after all image rows.
        zlib.extend([7, 0, 0, 0, 0]);
        let mut png = png_prefix();
        png.extend(chunk(b"IDAT", &zlib));
        png.extend(chunk(b"IEND", &[]));

        for config in [PngDecoderConfig::default(), PngDecoderConfig::strict()] {
            assert!(config.decode_request().decode(&png).is_err());
        }
        assert!(PngDecoderConfig::new().decode(&png).is_err());
    }
}
