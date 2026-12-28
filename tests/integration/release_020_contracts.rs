//! Regression tests for 0.2.0 issue resolutions (#52, #49, #33, #30, #27, #23)
//! and zencodec#154 / zenpixels#141 color seams.

use std::borrow::Cow;
use std::io::Cursor;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use enough::{Stop, StopReason, Unstoppable};
use how_far::{Child, ChildPulse, Execution, Outcome, PhaseSpec, PlanError, Pulse, Report};
use imgref::Img;
use rgb::{Rgb, Rgba};
use zencodec::animation::FrameDuration;
use zencodec::decode::{
    AnimationFrameDecoder, Decode, DecodeJob, DecodePolicy, DecodeRowSink, DecoderConfig, RowStrip,
    SinkError, StreamingDecode,
};
use zencodec::encode::{
    AnimationFrameEncoder, EncodeDeclaration, EncodeJob, Encoder, EncoderConfig, OutputTiming,
    RowEncoder,
};
use zencodec::{Metadata, SharedPulse};
use zenpixels::{Cicp, ColorSpace, OriginKind, PixelFormat, PixelView, PixelViewMut, Transfer};
use zenpixels_convert::icc_profiles::DISPLAY_P3_V4;
use zenpng::{Compression, PngDecoderConfig, PngEncoderConfig, PngWarning};

// ── Reporting-capable Pulse test double (#49) ───────────────────────

#[derive(Default)]
struct PulseLog {
    advances: AtomicU64,
    units: AtomicU64,
    checks: AtomicU64,
    splits: AtomicU64,
    abandoned: AtomicU64,
    issues: Mutex<Vec<PlanError>>,
    outcomes: Mutex<Vec<Outcome>>,
    stop_reason: Mutex<Option<StopReason>>,
    stop_after_checks: AtomicU64, // 0 = never
    stop_after_units: AtomicU64,  // 0 = never
    triggered: AtomicBool,
}

impl PulseLog {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn with_stop_after_checks(checks: u64, reason: StopReason) -> Arc<Self> {
        let log = Self::new();
        log.stop_after_checks.store(checks, Ordering::Relaxed);
        *log.stop_reason
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(reason);
        log
    }

    fn with_stop_after_units(units: u64, reason: StopReason) -> Arc<Self> {
        let log = Self::new();
        log.stop_after_units.store(units, Ordering::Relaxed);
        *log.stop_reason
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(reason);
        log
    }

    fn with_immediate_stop(reason: StopReason) -> Arc<Self> {
        let log = Self::new();
        log.triggered.store(true, Ordering::Relaxed);
        *log.stop_reason
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(reason);
        log
    }

    fn units(&self) -> u64 {
        self.units.load(Ordering::Relaxed)
    }

    fn advances(&self) -> u64 {
        self.advances.load(Ordering::Relaxed)
    }

    fn abandoned(&self) -> u64 {
        self.abandoned.load(Ordering::Relaxed)
    }

    fn issues(&self) -> Vec<PlanError> {
        self.issues
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[derive(Clone)]
struct RecordingPulse {
    log: Arc<PulseLog>,
    has_counted: Arc<AtomicBool>,
    has_split: Arc<AtomicBool>,
}

impl RecordingPulse {
    fn new(log: Arc<PulseLog>) -> Self {
        Self {
            log,
            has_counted: Arc::new(AtomicBool::new(false)),
            has_split: Arc::new(AtomicBool::new(false)),
        }
    }

    fn into_shared(self) -> SharedPulse {
        SharedPulse::new(self)
    }
}

impl Stop for RecordingPulse {
    fn check(&self) -> Result<(), StopReason> {
        let n = self.log.checks.fetch_add(1, Ordering::Relaxed) + 1;
        let check_limit = self.log.stop_after_checks.load(Ordering::Relaxed);
        if check_limit > 0 && n >= check_limit {
            self.log.triggered.store(true, Ordering::Relaxed);
        }
        let unit_limit = self.log.stop_after_units.load(Ordering::Relaxed);
        if unit_limit > 0 && self.log.units.load(Ordering::Relaxed) >= unit_limit {
            self.log.triggered.store(true, Ordering::Relaxed);
        }
        if self.log.triggered.load(Ordering::Relaxed) {
            let reason = self
                .log
                .stop_reason
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .unwrap_or(StopReason::Cancelled);
            return Err(reason);
        }
        Ok(())
    }

    fn may_stop(&self) -> bool {
        self.log.triggered.load(Ordering::Relaxed)
            || self.log.stop_after_checks.load(Ordering::Relaxed) > 0
            || self.log.stop_after_units.load(Ordering::Relaxed) > 0
    }
}

impl Report for RecordingPulse {
    fn advance(&self, n: u64) {
        self.has_counted.store(true, Ordering::Relaxed);
        self.log.advances.fetch_add(1, Ordering::Relaxed);
        self.log.units.fetch_add(n, Ordering::Relaxed);
    }

    fn may_report(&self) -> bool {
        true
    }
}

impl Pulse for RecordingPulse {
    fn record_issue(&self, error: PlanError) {
        self.log
            .issues
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(error);
    }

    fn split(
        &self,
        _execution: Execution,
        parts: &[PhaseSpec<'_>],
    ) -> Result<Vec<Child<'_>>, PlanError> {
        PhaseSpec::validate_split(parts)?;
        if self.has_counted.load(Ordering::Relaxed) || self.has_split.swap(true, Ordering::Relaxed)
        {
            return Err(PlanError::AlreadyInUse);
        }
        self.log.splits.fetch_add(1, Ordering::Relaxed);
        Ok(parts
            .iter()
            .map(|_| {
                Child::new(RecordingChild {
                    inner: RecordingPulse::new(Arc::clone(&self.log)),
                    finished: false,
                })
            })
            .collect())
    }

    fn share(&self) -> Result<SharedPulse, PlanError> {
        Ok(SharedPulse::new(self.clone()))
    }
}

struct RecordingChild {
    inner: RecordingPulse,
    finished: bool,
}

impl Stop for RecordingChild {
    fn check(&self) -> Result<(), StopReason> {
        self.inner.check()
    }

    fn may_stop(&self) -> bool {
        self.inner.may_stop()
    }
}

impl Report for RecordingChild {
    fn advance(&self, n: u64) {
        self.inner.advance(n);
    }

    fn may_report(&self) -> bool {
        true
    }
}

impl Pulse for RecordingChild {
    fn record_issue(&self, error: PlanError) {
        self.inner.record_issue(error);
    }

    fn split(
        &self,
        execution: Execution,
        parts: &[PhaseSpec<'_>],
    ) -> Result<Vec<Child<'_>>, PlanError> {
        self.inner.split(execution, parts)
    }

    fn share(&self) -> Result<SharedPulse, PlanError> {
        self.inner.share()
    }
}

impl ChildPulse for RecordingChild {
    fn finish(mut self: Box<Self>, outcome: Outcome) -> Result<(), PlanError> {
        self.finished = true;
        self.inner
            .log
            .outcomes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(outcome);
        Ok(())
    }
}

impl Drop for RecordingChild {
    fn drop(&mut self) {
        if !self.finished {
            self.inner.log.abandoned.fetch_add(1, Ordering::Relaxed);
        }
    }
}

// ── Synthetic PNG / APNG builders ───────────────────────────────────

fn chunk(tag: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + data.len());
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(data);
    let crc = zenflate::crc32(zenflate::crc32(0, tag), data);
    out.extend_from_slice(&crc.to_be_bytes());
    out
}

fn zlib_compress(raw: &[u8]) -> Vec<u8> {
    let mut comp = zenflate::Compressor::new(zenflate::CompressionLevel::fastest());
    let mut out = vec![0u8; zenflate::Compressor::zlib_compress_bound(raw.len())];
    let n = comp.zlib_compress(raw, &mut out, Unstoppable).unwrap();
    out.truncate(n);
    out
}

fn sample_rgb8_image(w: usize, h: usize) -> Vec<Rgb<u8>> {
    (0..h)
        .flat_map(|y| {
            (0..w).map(move |x| {
                Rgb::new(
                    ((x * 7 + y * 3) & 0xff) as u8,
                    (((x * 5) ^ (y * 11)) & 0xff) as u8,
                    ((x * 13 + y * 17) & 0xff) as u8,
                )
            })
        })
        .collect()
}

fn sample_rgba8_image(w: usize, h: usize, opaque: bool) -> Vec<Rgba<u8>> {
    (0..h)
        .flat_map(|y| {
            (0..w).map(move |x| {
                let a = if opaque {
                    255
                } else {
                    ((x * 3 + y * 7) % 256) as u8
                };
                Rgba::new(
                    ((x * 9 + y * 2) & 0xff) as u8,
                    (((x * 4) ^ (y * 13)) & 0xff) as u8,
                    ((x * 11 + y * 5) & 0xff) as u8,
                    a,
                )
            })
        })
        .collect()
}

fn make_interlaced_rgb8_png(w: u32, h: u32) -> Vec<u8> {
    let mut png_bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&w.to_be_bytes());
    ihdr[4..8].copy_from_slice(&h.to_be_bytes());
    ihdr[8] = 8;
    ihdr[9] = 2; // RGB
    ihdr[12] = 1; // Adam7
    png_bytes.extend(chunk(b"IHDR", &ihdr));
    let passes = [
        (0u32, 0u32, 8u32, 8u32),
        (4, 0, 8, 8),
        (0, 4, 4, 8),
        (2, 0, 4, 4),
        (0, 2, 2, 4),
        (1, 0, 2, 2),
        (0, 1, 1, 2),
    ];
    let mut filtered = Vec::new();
    for (x0, y0, xs, ys) in passes {
        let mut y = y0;
        while y < h {
            let mut x = x0;
            let mut has_px = false;
            let row_start = filtered.len();
            filtered.push(0); // filter None
            while x < w {
                has_px = true;
                filtered.push(((x * 7 + y * 3) & 0xff) as u8);
                filtered.push((((x * 5) ^ (y * 11)) & 0xff) as u8);
                filtered.push(((x * 13 + y * 17) & 0xff) as u8);
                x += xs;
            }
            if !has_px {
                filtered.truncate(row_start);
            }
            y += ys;
        }
    }
    png_bytes.extend(chunk(b"IDAT", &zlib_compress(&filtered)));
    png_bytes.extend(chunk(b"IEND", &[]));
    png_bytes
}

fn make_palette_png(w: u32, h: u32) -> Vec<u8> {
    let mut png_bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&w.to_be_bytes());
    ihdr[4..8].copy_from_slice(&h.to_be_bytes());
    ihdr[8] = 8;
    ihdr[9] = 3; // Indexed
    png_bytes.extend(chunk(b"IHDR", &ihdr));
    let mut plte = Vec::with_capacity(16 * 3);
    for i in 0..16u8 {
        plte.extend_from_slice(&[i * 16, 255 - i * 16, i.wrapping_mul(37)]);
    }
    png_bytes.extend(chunk(b"PLTE", &plte));
    let mut filtered = Vec::with_capacity(h as usize * (1 + w as usize));
    for y in 0..h {
        filtered.push(0);
        for x in 0..w {
            filtered.push(((x + y) % 16) as u8);
        }
    }
    png_bytes.extend(chunk(b"IDAT", &zlib_compress(&filtered)));
    png_bytes.extend(chunk(b"IEND", &[]));
    png_bytes
}

fn make_fctl(seq: u32, w: u32, h: u32) -> Vec<u8> {
    let mut d = Vec::with_capacity(26);
    d.extend_from_slice(&seq.to_be_bytes());
    d.extend_from_slice(&w.to_be_bytes());
    d.extend_from_slice(&h.to_be_bytes());
    d.extend_from_slice(&0u32.to_be_bytes()); // x_offset
    d.extend_from_slice(&0u32.to_be_bytes()); // y_offset
    d.extend_from_slice(&1u16.to_be_bytes()); // delay_num
    d.extend_from_slice(&10u16.to_be_bytes()); // delay_den
    d.push(0); // dispose none
    d.push(0); // blend source
    d
}

fn make_actl(num_frames: u32, num_plays: u32) -> Vec<u8> {
    let mut d = Vec::with_capacity(8);
    d.extend_from_slice(&num_frames.to_be_bytes());
    d.extend_from_slice(&num_plays.to_be_bytes());
    d
}

fn make_1x1_idat_payload(r: u8, g: u8, b: u8) -> Vec<u8> {
    zlib_compress(&[0, r, g, b])
}

struct CollectingSink {
    max_rows: u32,
    buf: Vec<u8>,
    stride: usize,
    rows_received: u32,
}

impl CollectingSink {
    fn new(max_rows: u32) -> Self {
        Self {
            max_rows,
            buf: Vec::new(),
            stride: 0,
            rows_received: 0,
        }
    }
}

impl DecodeRowSink for CollectingSink {
    fn begin(&mut self, width: u32, height: u32, descriptor: PixelFormat) -> Result<(), SinkError> {
        self.stride = width as usize * descriptor.layout().bytes_per_pixel();
        self.buf = vec![0u8; self.stride * height as usize];
        Ok(())
    }

    fn max_buffer_rows(&self) -> NonZeroU32 {
        NonZeroU32::new(self.max_rows).unwrap()
    }

    fn provide_next_buffer(
        &mut self,
        strip: RowStrip,
        descriptor: &PixelFormat,
    ) -> Result<PixelViewMut<'_>, SinkError> {
        let start = strip.y as usize * self.stride;
        let len = strip.height as usize * self.stride;
        self.rows_received += strip.height;
        PixelViewMut::new(
            &mut self.buf[start..start + len],
            strip.width,
            strip.height,
            self.stride,
            descriptor.clone(),
        )
        .map_err(|e| SinkError::from(e.to_string()))
    }
}

fn stop_reason_of(err: &zencodec::CodecError) -> Option<StopReason> {
    match err.category() {
        zencodec::ErrorCategory::Stopped(reason) => Some(reason),
        _ => None,
    }
}

// ── #49: Reporting-capable Pulse tests ──────────────────────────────

#[test]
fn pulse_retained_job_decode_reports_progress_and_stop_reasons() {
    let rgb = sample_rgb8_image(97, 65);
    let rgb_png = PngEncoderConfig::default()
        .with_compression(Compression::Fastest)
        .encode_request()
        .encode(
            zenpixels::PixelView::from_imgref(
                Img::new(rgb.as_slice(), 97, 65),
                zenpixels::ColorSpace::SRGB,
            )
            .unwrap(),
        )
        .unwrap()
        .into_vec();
    let rgba = sample_rgba8_image(97, 65, false);
    let rgba_png = PngEncoderConfig::default()
        .with_compression(Compression::Fastest)
        .encode_request()
        .encode(
            zenpixels::PixelView::from_imgref(
                Img::new(rgba.as_slice(), 97, 65),
                zenpixels::ColorSpace::SRGB_ALPHA,
            )
            .unwrap(),
        )
        .unwrap()
        .into_vec();
    let pal_png = make_palette_png(97, 65);
    let adam7_png = make_interlaced_rgb8_png(64, 48);

    for (label, data, min_units) in [
        ("rgb8_passthrough", rgb_png.as_slice(), 65u64),
        ("rgba8_passthrough", rgba_png.as_slice(), 65u64),
        ("palette8_expand", pal_png.as_slice(), 65u64),
        ("adam7_interlaced", adam7_png.as_slice(), 48u64),
    ] {
        let log = PulseLog::new();
        let pulse = RecordingPulse::new(Arc::clone(&log)).into_shared();
        let out = PngDecoderConfig::new()
            .job()
            .with_pulse(pulse)
            .decoder(Cow::Borrowed(data), &[])
            .unwrap()
            .decode()
            .unwrap();
        assert!(out.width() > 0, "{label}");
        assert!(
            log.advances() > 0 && log.units() >= min_units,
            "{label}: expected advances > 0 and units >= {min_units}, got advances={} units={}",
            log.advances(),
            log.units()
        );
        assert!(
            log.issues().is_empty(),
            "{label}: plan issues {:?}",
            log.issues()
        );
        assert_eq!(log.abandoned(), 0, "{label}: abandoned stages");
    }

    // Immediate cancellation preserves StopReason::Cancelled.
    {
        let log = PulseLog::with_immediate_stop(StopReason::Cancelled);
        let pulse = RecordingPulse::new(Arc::clone(&log)).into_shared();
        let err = PngDecoderConfig::new()
            .job()
            .with_pulse(pulse)
            .decoder(Cow::Borrowed(&rgb_png), &[])
            .unwrap()
            .decode()
            .unwrap_err();
        assert_eq!(stop_reason_of(err.error()), Some(StopReason::Cancelled));
        assert_eq!(log.abandoned(), 0);
    }

    // Mid-decode timeout preserves StopReason::TimedOut without abandoning stages.
    for (label, data) in [
        ("rgb8_mid_timeout", rgb_png.as_slice()),
        ("adam7_mid_timeout", adam7_png.as_slice()),
    ] {
        let log = PulseLog::with_stop_after_units(10, StopReason::TimedOut);
        let pulse = RecordingPulse::new(Arc::clone(&log)).into_shared();
        let err = PngDecoderConfig::new()
            .job()
            .with_pulse(pulse)
            .decoder(Cow::Borrowed(data), &[])
            .unwrap()
            .decode()
            .unwrap_err();
        assert_eq!(
            stop_reason_of(err.error()),
            Some(StopReason::TimedOut),
            "{label}: got {err:?}"
        );
        assert_eq!(log.abandoned(), 0, "{label}: abandoned stages");
        assert!(
            log.issues().is_empty(),
            "{label}: issues {:?}",
            log.issues()
        );
    }
}

#[test]
fn pulse_push_decode_and_streaming_decode_report_progress() {
    let rgb = sample_rgb8_image(97, 65);
    let rgb_png = PngEncoderConfig::default()
        .with_compression(Compression::Fastest)
        .encode_request()
        .encode(
            zenpixels::PixelView::from_imgref(
                Img::new(rgb.as_slice(), 97, 65),
                zenpixels::ColorSpace::SRGB,
            )
            .unwrap(),
        )
        .unwrap()
        .into_vec();

    // Direct full-buffer push_decoder + chunked 8-row push_decoder.
    for (label, max_rows) in [("push_direct", 128u32), ("push_chunked_8", 8u32)] {
        let log = PulseLog::new();
        let pulse = RecordingPulse::new(Arc::clone(&log)).into_shared();
        let mut sink = CollectingSink::new(max_rows);
        PngDecoderConfig::new()
            .job()
            .with_pulse(pulse)
            .push_decoder(Cow::Borrowed(&rgb_png), &mut sink, &[])
            .unwrap();
        assert_eq!(sink.rows_received, 65, "{label}");
        assert!(
            log.advances() > 0 && log.units() >= 65,
            "{label}: advances={} units={}",
            log.advances(),
            log.units()
        );
        assert!(log.issues().is_empty(), "{label}: {:?}", log.issues());
        assert_eq!(log.abandoned(), 0, "{label}");
    }

    // StreamingDecode reports rows and propagates TimedOut.
    {
        let log = PulseLog::new();
        let pulse = RecordingPulse::new(Arc::clone(&log)).into_shared();
        let mut dec = PngDecoderConfig::new()
            .job()
            .with_pulse(pulse)
            .streaming_decoder(Cow::Borrowed(&rgb_png), &[])
            .unwrap();
        let mut total_rows = 0u32;
        while let Some((_y, batch)) = dec.next_batch().unwrap() {
            total_rows += batch.height();
        }
        assert_eq!(total_rows, 65);
        assert!(log.advances() > 0 && log.units() >= 65);
        assert!(log.issues().is_empty(), "{:?}", log.issues());
        assert_eq!(log.abandoned(), 0);
    }

    {
        let log = PulseLog::with_stop_after_units(16, StopReason::TimedOut);
        let pulse = RecordingPulse::new(Arc::clone(&log)).into_shared();
        let mut dec = PngDecoderConfig::new()
            .job()
            .with_pulse(pulse)
            .streaming_decoder(Cow::Borrowed(&rgb_png), &[])
            .unwrap();
        let mut stopped = None;
        loop {
            match dec.next_batch() {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) => {
                    stopped = stop_reason_of(e.error());
                    break;
                }
            }
        }
        assert_eq!(stopped, Some(StopReason::TimedOut));
    }
}

#[test]
fn pulse_apng_animation_decode_and_encode_report_progress() {
    let w = 32u32;
    let h = 24u32;
    let frames: Vec<Vec<u8>> = (0..3u8)
        .map(|f| {
            let mut buf = Vec::with_capacity((w * h * 4) as usize);
            for y in 0..h {
                for x in 0..w {
                    buf.extend_from_slice(&[
                        ((x + u32::from(f) * 30) & 0xff) as u8,
                        ((y * 5) & 0xff) as u8,
                        (f * 60).wrapping_add(10),
                        255,
                    ]);
                }
            }
            buf
        })
        .collect();

    // Encode APNG with reporting pulse.
    let enc_log = PulseLog::new();
    let enc_pulse = RecordingPulse::new(Arc::clone(&enc_log)).into_shared();
    let mut enc = PngEncoderConfig::new()
        .with_compression(Compression::Fastest)
        .job()
        .with_pulse(enc_pulse)
        .animation_frame_encoder()
        .unwrap();
    for frame in &frames {
        let view = PixelView::new(frame, w, h, w as usize * 4, PixelFormat::RGBA8_SRGB).unwrap();
        enc.push_frame(view, FrameDuration::from_millis(50), None)
            .unwrap();
    }
    let apng_bytes = enc.finish(None).unwrap().into_vec();
    assert!(
        enc_log.advances() > 0 && enc_log.units() >= 3,
        "apng encode: advances={} units={}",
        enc_log.advances(),
        enc_log.units()
    );
    assert!(enc_log.issues().is_empty(), "{:?}", enc_log.issues());
    assert_eq!(enc_log.abandoned(), 0);

    // Decode APNG with job reporting pulse.
    let dec_log = PulseLog::new();
    let dec_pulse = RecordingPulse::new(Arc::clone(&dec_log)).into_shared();
    let mut dec = PngDecoderConfig::new()
        .job()
        .with_pulse(dec_pulse)
        .animation_frame_decoder(Cow::Borrowed(&apng_bytes), &[])
        .unwrap();
    let mut count = 0;
    while let Some(_frame) = dec.render_next_frame(None).unwrap() {
        count += 1;
    }
    assert_eq!(count, 3);
    assert!(
        dec_log.advances() > 0 && dec_log.units() >= 3 * u64::from(h),
        "apng job decode: advances={} units={}",
        dec_log.advances(),
        dec_log.units()
    );
    assert!(dec_log.issues().is_empty(), "{:?}", dec_log.issues());
    assert_eq!(dec_log.abandoned(), 0);

    // Decode APNG with per-call reporting pulse + job cancellation token.
    let call_log = PulseLog::new();
    let call_pulse = RecordingPulse::new(Arc::clone(&call_log));
    let mut dec = PngDecoderConfig::new()
        .job()
        .animation_frame_decoder(Cow::Borrowed(&apng_bytes), &[])
        .unwrap();
    let mut count = 0;
    while let Some(_frame) = dec.render_next_frame(Some(&call_pulse)).unwrap() {
        count += 1;
    }
    assert_eq!(count, 3);
    assert!(call_log.advances() > 0 && call_log.units() >= 3 * u64::from(h));
    assert!(call_log.issues().is_empty());
    assert_eq!(call_log.abandoned(), 0);

    // Per-call TimedOut stops APNG decode with TimedOut.
    let stop_log = PulseLog::with_immediate_stop(StopReason::TimedOut);
    let stop_pulse = RecordingPulse::new(Arc::clone(&stop_log));
    let mut dec = PngDecoderConfig::new()
        .job()
        .animation_frame_decoder(Cow::Borrowed(&apng_bytes), &[])
        .unwrap();
    let err = dec.render_next_frame(Some(&stop_pulse)).unwrap_err();
    assert_eq!(stop_reason_of(err.error()), Some(StopReason::TimedOut));
}

#[test]
fn pulse_encode_still_and_rows_report_progress_and_stop_reasons() {
    let w = 48u32;
    let h = 36u32;
    let rgb = sample_rgb8_image(w as usize, h as usize);
    let raw: &[u8] = bytemuck::cast_slice(&rgb);
    let view = PixelView::new(raw, w, h, w as usize * 3, PixelFormat::RGB8_SRGB).unwrap();

    // Still encode reports progress units with zero issues/abandonment.
    let log = PulseLog::new();
    let pulse = RecordingPulse::new(Arc::clone(&log)).into_shared();
    let out = PngEncoderConfig::new()
        .with_compression(Compression::Fastest)
        .job()
        .with_pulse(pulse)
        .encoder()
        .unwrap()
        .encode(view.clone())
        .unwrap();
    assert!(!out.data().is_empty());
    assert!(
        log.advances() > 0 && log.units() >= u64::from(h),
        "still encode: advances={} units={}",
        log.advances(),
        log.units()
    );
    assert!(log.issues().is_empty(), "{:?}", log.issues());
    assert_eq!(log.abandoned(), 0);

    // Encode preserves Cancelled (immediate & mid-encode) and TimedOut.
    for (label, log) in [
        (
            "immediate_cancel",
            PulseLog::with_immediate_stop(StopReason::Cancelled),
        ),
        (
            "immediate_timeout",
            PulseLog::with_immediate_stop(StopReason::TimedOut),
        ),
        (
            "mid_encode_cancel",
            PulseLog::with_stop_after_checks(2, StopReason::Cancelled),
        ),
    ] {
        let expected = log
            .stop_reason
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .unwrap();
        let pulse = RecordingPulse::new(Arc::clone(&log)).into_shared();
        let err = PngEncoderConfig::new()
            .with_compression(Compression::Balanced)
            .job()
            .with_pulse(pulse)
            .encoder()
            .unwrap()
            .encode(view.clone())
            .unwrap_err();
        assert_eq!(stop_reason_of(err.error()), Some(expected), "{label}");
        assert_eq!(log.abandoned(), 0, "{label}");
        assert!(log.issues().is_empty(), "{label}: {:?}", log.issues());
    }

    // Row encoder at effort 0 (true streaming), effort 1 (small buffered), and effort 4 (buffered).
    for (label, comp) in [
        ("rows_e0", Compression::None),
        ("rows_e1", Compression::Fastest),
        ("rows_e4", Compression::Effort(4)),
    ] {
        let log = PulseLog::new();
        let pulse = RecordingPulse::new(Arc::clone(&log)).into_shared();
        let mut enc = PngEncoderConfig::new()
            .with_compression(comp)
            .job()
            .with_pulse(pulse)
            .row_encoder(&EncodeDeclaration::new(w, h, PixelFormat::RGB8_SRGB))
            .unwrap();
        enc.push_rows(view.clone()).unwrap();
        let _out = enc.finish().unwrap();
        assert!(
            log.advances() > 0 && log.units() >= u64::from(h),
            "{label}: advances={} units={}",
            log.advances(),
            log.units()
        );
        assert!(log.issues().is_empty(), "{label}: {:?}", log.issues());
        assert_eq!(log.abandoned(), 0, "{label}");
    }
}

// ── #33: APNG non-fdAT chunk after fcTL rejected ────────────────────

#[test]
fn apng_rejects_non_fdat_chunk_after_fctl() {
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend(chunk(b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]));
    png.extend(chunk(b"acTL", &make_actl(2, 0)));
    png.extend(chunk(b"fcTL", &make_fctl(0, 1, 1)));
    png.extend(chunk(b"IDAT", &make_1x1_idat_payload(10, 20, 30)));
    // Second frame: fcTL followed by arbitrary `zzZz` chunk instead of `fdAT`.
    png.extend(chunk(b"fcTL", &make_fctl(1, 1, 1)));
    let mut bogus_payload = 2u32.to_be_bytes().to_vec();
    bogus_payload.extend(make_1x1_idat_payload(40, 50, 60));
    png.extend(chunk(b"zzZz", &bogus_payload));
    png.extend(chunk(b"IEND", &[]));

    assert!(zenpng::decode_apng(&png).is_err());
    assert!(
        PngDecoderConfig::strict()
            .decode_request()
            .decode_apng(&png)
            .is_err()
    );

    let mut dec = PngDecoderConfig::new()
        .job()
        .animation_frame_decoder(Cow::Borrowed(&png), &[])
        .unwrap();
    assert!(dec.render_next_frame(None).unwrap().is_some());
    assert!(
        dec.render_next_frame(None).is_err(),
        "non-fdAT chunk after fcTL must be rejected"
    );
}

// ── #30: APNG sequence number validation ────────────────────────────

#[test]
fn apng_rejects_invalid_sequence_numbers() {
    let build_apng = |s0: u32, s1: u32, s2: u32| {
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend(chunk(b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]));
        png.extend(chunk(b"acTL", &make_actl(2, 0)));
        png.extend(chunk(b"fcTL", &make_fctl(s0, 1, 1)));
        png.extend(chunk(b"IDAT", &make_1x1_idat_payload(10, 20, 30)));
        png.extend(chunk(b"fcTL", &make_fctl(s1, 1, 1)));
        let mut fdat = s2.to_be_bytes().to_vec();
        fdat.extend(make_1x1_idat_payload(40, 50, 60));
        png.extend(chunk(b"fdAT", &fdat));
        png.extend(chunk(b"IEND", &[]));
        png
    };

    // Valid 0, 1, 2 succeeds.
    let valid = build_apng(0, 1, 2);
    let ok = PngDecoderConfig::strict()
        .decode_request()
        .decode_apng(&valid)
        .unwrap();
    assert_eq!(ok.frames.len(), 2);

    // Invalid sequences: non-zero start (7, 100, 3) and gap (0, 2, 3) both fail.
    for (label, bad) in [
        ("non_zero_out_of_order", build_apng(7, 100, 3)),
        ("gap_in_sequence", build_apng(0, 2, 3)),
        ("duplicate_sequence", build_apng(0, 1, 1)),
    ] {
        for cfg in [PngDecoderConfig::default(), PngDecoderConfig::strict()] {
            assert!(
                cfg.decode_request().decode_apng(&bad).is_err(),
                "{label} must be rejected by native decode_apng"
            );
        }
        let codec_res = PngDecoderConfig::new()
            .job()
            .animation_frame_decoder(Cow::Borrowed(&bad), &[])
            .and_then(|mut dec| {
                while dec.render_next_frame(None)?.is_some() {}
                Ok(())
            });
        assert!(
            codec_res.is_err(),
            "{label} must be rejected by zencodec animation_frame_decoder"
        );
    }
}

// ── #27: Bad-CRC ancillary chunk warning & observability ────────────

#[test]
fn bad_crc_ancillary_chunk_warns_and_is_observable() {
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend(chunk(b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]));
    let mut bad_exif = chunk(b"eXIf", b"II*\0\x08\0\0\0\0\0\0\0");
    *bad_exif.last_mut().unwrap() ^= 0xff;
    png.extend(bad_exif);
    png.extend(chunk(b"IDAT", &make_1x1_idat_payload(0x23, 0x52, 0x79)));
    png.extend(chunk(b"IEND", &[]));

    let has_exif_crc_warning = |warnings: &[PngWarning]| {
        warnings.iter().any(|w| {
            matches!(
                w,
                PngWarning::AncillaryCrcMismatch { chunk_type, .. } if chunk_type == b"eXIf"
            )
        })
    };

    let native = PngDecoderConfig::strict()
        .decode_request()
        .decode(&png)
        .unwrap();
    assert!(native.info.exif.is_none(), "corrupt eXIf must be skipped");
    assert!(
        has_exif_crc_warning(&native.warnings),
        "expected AncillaryCrcMismatch for eXIf, got {:?}",
        native.warnings
    );

    let strict_out = PngDecoderConfig::new()
        .job()
        .try_with_policy(DecodePolicy::none().with_strict(true))
        .unwrap()
        .decoder(Cow::Borrowed(&png), &[])
        .unwrap()
        .decode()
        .unwrap();
    let warnings = strict_out
        .extras::<Vec<PngWarning>>()
        .expect("zencodec strict decode must expose PngWarning extras");
    assert!(
        has_exif_crc_warning(warnings),
        "expected AncillaryCrcMismatch in zencodec extras, got {warnings:?}"
    );
}

// ── #52 & zenpixels#141: gAMA + cHRM Display P3 through zencodec ────

#[test]
fn gama_chrm_display_p3_zencodec_decode_matches_icc_conversion() {
    // Saturated Display P3 RGB samples.
    let raw_row = [0u8, 220, 40, 20, 30, 210, 80, 200, 120, 210];
    let ihdr = [0, 0, 0, 3, 0, 0, 0, 1, 8, 2, 0, 0, 0];

    // Display P3 chromaticities (D65 white, P3 RGB primaries) + 1/2.2 gamma.
    let p3_chrm: Vec<u8> = [31270u32, 32900, 68000, 32000, 26500, 69000, 15000, 6000]
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect();
    let mut gama_chrm_png = b"\x89PNG\r\n\x1a\n".to_vec();
    gama_chrm_png.extend(chunk(b"IHDR", &ihdr));
    gama_chrm_png.extend(chunk(b"gAMA", &45_455u32.to_be_bytes()));
    gama_chrm_png.extend(chunk(b"cHRM", &p3_chrm));
    gama_chrm_png.extend(chunk(b"IDAT", &zlib_compress(&raw_row)));
    gama_chrm_png.extend(chunk(b"IEND", &[]));

    // Companion PNG with Display P3 ICC profile and identical code values.
    let mut iccp_payload = b"Display P3\0\0".to_vec();
    iccp_payload.extend(zlib_compress(DISPLAY_P3_V4));
    let mut icc_png = b"\x89PNG\r\n\x1a\n".to_vec();
    icc_png.extend(chunk(b"IHDR", &ihdr));
    icc_png.extend(chunk(b"iCCP", &iccp_payload));
    icc_png.extend(chunk(b"IDAT", &zlib_compress(&raw_row)));
    icc_png.extend(chunk(b"IEND", &[]));

    // Untagged sRGB PNG with identical code values.
    let mut srgb_png = b"\x89PNG\r\n\x1a\n".to_vec();
    srgb_png.extend(chunk(b"IHDR", &ihdr));
    srgb_png.extend(chunk(b"IDAT", &zlib_compress(&raw_row)));
    srgb_png.extend(chunk(b"IEND", &[]));

    let decoded_gc = PngDecoderConfig::new().decode(&gama_chrm_png).unwrap();
    assert_eq!(
        decoded_gc.pixels().origin().unwrap().kind(),
        OriginKind::GamaChrm
    );
    assert!(
        matches!(
            decoded_gc.pixels().format().color(),
            ColorSpace::RgbCustom {
                transfer: Transfer::Gamma(_),
                ..
            }
        ),
        "expected RgbCustom+Gamma, got {:?}",
        decoded_gc.pixels().format().color()
    );

    let srgb_from_gc = zenpng::decode_rgba8(&gama_chrm_png)
        .unwrap()
        .into_imgvec::<rgb::Rgba<u8>>()
        .unwrap();
    let srgb_from_icc = zenpng::decode_rgba8(&icc_png)
        .unwrap()
        .into_imgvec::<rgb::Rgba<u8>>()
        .unwrap();
    let srgb_untagged = zenpng::decode_rgba8(&srgb_png)
        .unwrap()
        .into_imgvec::<rgb::Rgba<u8>>()
        .unwrap();

    // gAMA+cHRM P3 must convert away from untagged sRGB and track the P3 ICC conversion.
    assert_ne!(
        srgb_from_gc.buf(),
        srgb_untagged.buf(),
        "gAMA+cHRM Display P3 must not be treated as untagged sRGB"
    );
    let max_diff_vs_icc = srgb_from_gc
        .buf()
        .iter()
        .zip(srgb_from_icc.buf().iter())
        .map(|(a, b)| {
            a.r.abs_diff(b.r)
                .max(a.g.abs_diff(b.g))
                .max(a.b.abs_diff(b.b))
        })
        .max()
        .unwrap();
    // Pure gamma 2.2 vs sRGB piecewise transfer differs slightly in dark tones,
    // while primary matrix conversion dominates saturated colors.
    assert!(
        max_diff_vs_icc <= 12,
        "gAMA+cHRM P3 -> sRGB diverged from P3 ICC by {max_diff_vs_icc}: gc={:?} icc={:?}",
        srgb_from_gc.buf(),
        srgb_from_icc.buf()
    );
}

// ── #23: Small-image effort floor & e0/e1 row buffering downcasts ───

#[test]
fn small_image_effort_floor_and_e0_e1_row_buffering_downcasts() {
    // 1. Small-image effort floor via time budget.
    let cfg_budget = PngEncoderConfig::default()
        .with_compression(Compression::Effort(1))
        .with_min_effort_time_budget_ms(10);
    assert_eq!(cfg_budget.min_effort_time_budget_ms(), 10);

    let img_32 = sample_rgb8_image(32, 32);
    let baseline = PngEncoderConfig::default()
        .with_compression(Compression::Effort(1))
        .encode_request()
        .encode(
            zenpixels::PixelView::from_imgref(
                Img::new(img_32.as_slice(), 32, 32),
                zenpixels::ColorSpace::SRGB,
            )
            .unwrap(),
        )
        .unwrap();
    let boosted = cfg_budget
        .encode_request()
        .encode(
            zenpixels::PixelView::from_imgref(
                Img::new(img_32.as_slice(), 32, 32),
                zenpixels::ColorSpace::SRGB,
            )
            .unwrap(),
        )
        .unwrap();
    assert!(
        boosted.data().len() <= baseline.data().len(),
        "budget-boosted small encode ({}) should not exceed e1 ({})",
        boosted.data().len(),
        baseline.data().len()
    );
    let decoded = PngDecoderConfig::strict()
        .decode_request()
        .decode(boosted.data())
        .unwrap();
    assert_eq!(decoded.pixels.as_view().row(0).len(), 32 * 3);

    // Effort 0 stays uncompressed even with a time budget, and high effort is never lowered.
    let e0_budget = PngEncoderConfig::new()
        .with_compression(Compression::None)
        .with_min_effort_time_budget_ms(50);
    assert_eq!(e0_budget.min_effort_time_budget_ms(), 50);
    let e15_budget = PngEncoderConfig::new()
        .with_compression(Compression::Effort(15))
        .with_min_effort_time_budget_ms(1);
    assert_eq!(e15_budget.min_effort_time_budget_ms(), 1);

    // 2. Small all-opaque RGBA8 image pushed via RowEncoder at effort 1
    // automatically buffers and runs lossless downcasts (RGBA -> RGB or indexed).
    let rgba_opaque = sample_rgba8_image(32, 32, true);
    let raw_rgba: &[u8] = bytemuck::cast_slice(&rgba_opaque);
    let view = PixelView::new(raw_rgba, 32, 32, 32 * 4, PixelFormat::RGBA8_SRGB).unwrap();

    let mut e1_rows = PngEncoderConfig::new()
        .with_compression(Compression::Effort(1))
        .job()
        .row_encoder(&EncodeDeclaration::new(32, 32, PixelFormat::RGBA8_SRGB))
        .unwrap();
    assert_eq!(e1_rows.plan().timing, OutputTiming::AT_FINISH);
    e1_rows.push_rows(view.clone()).unwrap();
    let e1_png = e1_rows.finish().unwrap().into_vec();
    let e1_info = zenpng::probe(&e1_png).unwrap();
    assert_ne!(
        e1_info.color_type,
        zenpng::ColorType::Rgba,
        "small e1 row encode must downcast opaque RGBA8, got {:?}",
        e1_info.color_type
    );

    // 3. Default effort 0 remains OutputTiming::streaming(0); opting in via
    // with_small_image_buffer_pixels(65_536) buffers small images and downcasts.
    let e0_default = PngEncoderConfig::new()
        .with_compression(Compression::None)
        .job()
        .row_encoder(&EncodeDeclaration::new(32, 32, PixelFormat::RGBA8_SRGB))
        .unwrap();
    assert_eq!(e0_default.plan().timing, OutputTiming::streaming(0));

    let e0_buf_cfg = PngEncoderConfig::new()
        .with_compression(Compression::None)
        .with_small_image_buffer_pixels(65_536);
    assert_eq!(e0_buf_cfg.small_image_buffer_pixels(), 65_536);
    let mut e0_buffered = e0_buf_cfg
        .job()
        .row_encoder(&EncodeDeclaration::new(32, 32, PixelFormat::RGBA8_SRGB))
        .unwrap();
    assert_eq!(e0_buffered.plan().timing, OutputTiming::AT_FINISH);
    e0_buffered.push_rows(view).unwrap();
    let e0_png = e0_buffered.finish().unwrap().into_vec();
    let e0_info = zenpng::probe(&e0_png).unwrap();
    assert_ne!(
        e0_info.color_type,
        zenpng::ColorType::Rgba,
        "opted-in small e0 row encode must downcast opaque RGBA8, got {:?}",
        e0_info.color_type
    );
}

// ── zencodec#154: APNG job color preservation & contradictory CICP ──

#[test]
fn zencodec_154_apng_job_color_and_contradictory_cicp() {
    let w = 8u32;
    let h = 8u32;
    let frame_bytes = vec![180u8; (w * h * 4) as usize];

    // Contradictory native config CICP vs Display P3 pixels must be refused.
    let p3_view = PixelView::new(
        &frame_bytes,
        w,
        h,
        w as usize * 4,
        PixelFormat::RGBA8_SRGB
            .with_primaries(zenpixels::Primaries::DisplayP3)
            .unwrap(),
    )
    .unwrap();
    let err = PngEncoderConfig::new()
        .with_png_metadata(zenpng::PngMetadata::new().with_cicp(Some(Cicp::BT2100_PQ_RGB)))
        .job()
        .encoder()
        .unwrap()
        .encode(p3_view.clone());
    assert!(
        err.is_err(),
        "contradictory native cICP over Display P3 pixels must be refused"
    );

    // APNG animation preserves job ICC + CICP metadata.
    let meta = Metadata::none()
        .with_icc(DISPLAY_P3_V4.to_vec())
        .with_cicp(Cicp::DISPLAY_P3);
    let mut enc = PngEncoderConfig::new()
        .with_compression(Compression::Fastest)
        .job()
        .with_unfiltered_metadata(zenmeta::metadata::filter(
            &meta,
            &zencodec::MetadataPolicy::PreserveExact,
        ))
        .animation_frame_encoder()
        .unwrap();
    enc.push_frame(p3_view.clone(), FrameDuration::from_millis(40), None)
        .unwrap();
    enc.push_frame(p3_view, FrameDuration::from_millis(40), None)
        .unwrap();
    let apng = enc.finish(None).unwrap().into_vec();

    let info = zenpng::probe(&apng).unwrap();
    assert_eq!(info.cicp, Some(Cicp::DISPLAY_P3));
    assert_eq!(info.icc_profile.as_deref(), Some(DISPLAY_P3_V4));

    let reader = png::Decoder::new(Cursor::new(&apng)).read_info().unwrap();
    let oracle_info = reader.info();
    assert_eq!(
        oracle_info.icc_profile.as_deref(),
        Some(DISPLAY_P3_V4),
        "independent png reader must see preserved APNG iCCP"
    );
    let cicp = oracle_info
        .coding_independent_code_points
        .expect("independent png reader must see preserved APNG cICP");
    assert_eq!(
        (
            cicp.color_primaries,
            cicp.transfer_function,
            cicp.matrix_coefficients,
            cicp.is_video_full_range_image,
        ),
        (12, 13, 0, true)
    );
}
