# Changelog

[![commits since latest release](https://img.shields.io/github/commits-since/imazen/zenpng/latest?style=flat-square)](https://github.com/imazen/zenpng/releases)

All notable changes to zenpng are documented here.

## [0.2.1] - 2026-12-20

### Added

- `ZenquantQuantizer::with_temporal_tolerance(f32)` to configure OKLab
  temporal-lock tolerance for multi-frame APNG remapping (default `0.005`,
  `0.0` for exact-pixel-only locking, or higher values such as `0.015`–`0.025`
  for stronger video-to-APNG compression).
- `ZenquantQuantizer::with_optimize_for(zenquant::OptimizeFor)` to select
  between `Balanced` and `Quality` quantization targets.
- `Quantizer::without_quality_metrics(&self)` (default `None`, implemented by
  `ZenquantQuantizer`) so callers that do not need per-frame MPE/SSIM2 scores
  can bypass metric passes and use `TemporalRemapper`.

### Changed

- Upgrade `zenquant` to `0.2.1`, wiring `TemporalRemapper` into
  `ZenquantQuantizer::quantize_multi_frame` and reserving a transparent entry
  at palette index `0` (1-byte `tRNS`) for opaque multi-frame APNGs (both
  quantized and exact-palette paths) so `APNG_BLEND_OP_OVER` can mask unchanged
  pixels across frames.
- Enable `APNG_BLEND_OP_OVER` transparent-pixel masking in indexed APNG
  encoding at fast efforts (`effort <= 2`) in addition to higher efforts.
- Map `zenquant::QuantizeError::{Cancelled, TooManyPixels}` into the
  corresponding `zencodec::errors::CategorizedError` variants.

### Fixed

- Fix indexed APNG `APNG_DISPOSE_OP_BACKGROUND` canvas corruption when palette
  index `0` is opaque by restricting `DISPOSE_BG` (and frame-0 `DISPOSE_PREV`)
  to palettes with an explicit transparent entry and clearing with that
  transparent index.

### Performance

- Skip `how_far::Stages::define` heap allocations when `!pulse.may_report()`
  and guard per-row `Paced` calls on `may_report() || may_stop()`.
- Add exact row-0 unfilter helpers (`Up == None`, `Paeth == Sub`,
  `Average(a, 0) = a >> 1`) to eliminate zeroed predecessor row allocations
  across decode paths, and unfilter APNG frames directly into output when
  `RowExpander::is_copy()` holds.
- Move `ColorIndex` (3 KiB) to the stack (lazily initialized only when indexed
  downcast is enabled), hand off post-palette-overflow RGBA8 scan tails to SIMD
  kernels, and pre-check RGB8 grayscale in SIMD with a single-pass `[u16; 256]`
  LUT (up to 1.55× faster opaque RGBA8 and 2.50× faster grayscale RGB8 fast-effort
  encodes).
- Add zero-scratch `#[autoversion]` single-filter encoding (`Strategy::Single`),
  eliminate per-row `prev_row` copies in adaptive/brute-force filter paths, fuse
  `precompute_all_filters_into` into one hoisted SIMD loop, and simplify
  `paeth_predictor`.

## [0.2.0] - 2026-12-09

### Highlights

- **Published 0.2/0.6 codec ecosystem:** Adopts published `zencodec 0.2`, `zenmeta 0.1`, `zenpixels 0.6`, `zenpixels-convert 0.6.1`, `zenflate 0.6.0`, `zenquant 0.1.4`, `how-far 0.1.0`, `garb 0.3.0`, and `linear-srgb 0.7.1`.
- **zenflate 0.6.0 integration:** Retires the optional `zenzop` dependency (keeping `zopfli = []` as a deprecated compatibility no-op) now that `zenflate 0.6.0`'s built-in `FullOptimal` surpasses it at efforts 31–200; wires lazy `Checkpoint` co-optimization with thread-schedule-deterministic stagnation pruning, cooperative `TimeBudget` handling, and type-safe `StripKind`/`StripDecoder`.
- **Reporting-capable `how-far` `Pulse` integration:** Preserves reporting-capable `how_far::Pulse` progress reporting and `<= 20 ms` cooperative cancellation (`StopReason::Cancelled` and `StopReason::TimedOut`) across native retained-job decode, push decode, streaming decode, interlaced Adam7 decode, `iDOT` parallel decode, APNG frame decode/encode, still encode, and row encode.
- **Operating points, effort floor & small-image row buffering:** Wires fixed, adaptive, native, and archival effort requests through still, row, and animation encoders with `PngCustomParams`; adds `with_min_effort_time_budget_ms` (soft per-image effort floor for small images) and `with_small_image_buffer_pixels` (plus automatic small-image buffering at effort 1 so lossless downcasts run).
- **Color authority & metadata fidelity:** Preserves `gAMA` + `cHRM` (`ColorSpace::RgbCustom` + `Transfer::Gamma` + `OriginKind::GamaChrm`), `sBIT`, exact `cLLI`/`mDCV` HDR payloads, arbitrary ancillary chunks (`unknown_chunks`), `tEXt`/`iTXt` Latin-1/UTF-8 writing, field-only EXIF orientation emission, and checked `embed_icc`/`allow_icc`/`allow_truncated` policies across still, row, and APNG paths.
- **APNG & PNG compliance:** Strictly validates APNG `fcTL`/`fdAT` sequence numbers and chunk types, terminates probe and decode at `IEND`, aligns preflight and decode CRC policy, reports `PngWarning::InvalidIccProfile` and `PngWarning::AncillaryCrcMismatch`, handles trailing DEFLATE errors consistently across decode-ahead boundaries, and adds one-call `PngDecodeConfig::decode_rgba8`.

### Breaking changes

- Native decode returns `zenpixels 0.6` `PixelBuf`; the `zencodec` adapters accept `PixelView` and declare `PixelFormat` / `ImageSpec`. Use `as_view().try_as_imgref()` for typed borrows and keep `PngInfo` for exact color chunk values.
- `PngProbe` is now `#[non_exhaustive]` and carries original `gAMA`/`cHRM` values; construct it with `detect::probe` or `PngProbe::from_info`.
- Removed the deprecated `unchecked` Cargo feature (all builds unconditionally forbid unsafe code).
- Removed `Sync` from `PngEncoder` and `UnwindSafe`/`RefUnwindSafe` from `PngDecodeOutput`, `ApngFrame`, `ApngDecodeOutput`, and `PngAnimationFrameEncoder`.
- The `zencodec` adapter adopts `zencodec 0.2` Pulse controls (`with_pulse` / `SharedPulse`, optional `Pulse` on animation codecs, and `RewriteRequest` for `metadata::rewrite`).
- Encodes refuse contradictory color metadata, unsupported `f32` contexts, or policy-forbidden color carriers at `begin` / preflight instead of silently emitting relabelled files.

### Added

- `PngDecodeConfig::decode_rgba8` one-call sRGB RGBA8 convenience decoder.
- `EncodeConfig::{with_min_effort_time_budget_ms, min_effort_time_budget_ms, with_small_image_buffer_pixels, small_image_buffer_pixels}` and matching `PngEncoderConfig` forwarding builders.
- `zencodec` `EncodeJob::plan_encode` / `RowEncoder` streaming output (`pending_output`, `take_output`) for effort 0 and multi-strip efforts, plus APNG frame streaming when frame count is declared and cross-frame optimization is off.
- `PngDecodeConfig::collect_unknown_chunks` and `EncodeConfig::unknown_chunks` for verbatim ancillary chunk passthrough.
- Exact `cLLI` (`content_light_level_raw`) and `mDCV` (`mastering_display_raw`) HDR payload roundtrip and `sBIT` retention.
- `zencodec` `WholeFileIncremental` incremental decode and `controlled-decode` feature.
- `inventory` feature for streaming PNG chunk/metadata inventory including inflated `zTXt`/`iTXt` text.
- `impl enough::AsStopReason for PngError`.

### Fixed

- Preserve `gAMA` + `cHRM` chromaticity and transfer information through both native `PngInfo` and `zencodec` `PixelFormat` (`ColorSpace::RgbCustom` + `Transfer::Gamma`) so Display P3 `gAMA`/`cHRM` PNGs convert accurately instead of falling back to untagged sRGB.
- Preserve reporting-capable `how_far::Pulse` through retained-job native decode, push decode, streaming decode, APNG animation decode/encode, and still/row encode without dropping progress reporting or abandoning stages.
- Reject non-`fdAT` chunks following `fcTL` in APNG streams and strictly validate monotonic shared `fcTL`/`fdAT` sequence numbers starting at `0`.
- Stop `RowDecoder` and `detect::probe` at `IEND` so post-`IEND` `IDAT`/`tEXt` chunks are ignored consistently.
- Drain trailing DEFLATE bytes consistently after the last image row regardless of decode-ahead window size.
- Align `DecodeJob` preflight CRC checks with the active decode CRC policy.
- Emit `PngWarning::InvalidIccProfile` on malformed `iCCP` chunks and `PngWarning::AncillaryCrcMismatch` on corrupt ancillary chunks (accessible in both native `warnings` and `zencodec` extras), and normalize Latin-1 `creating_tool` text between probe and decode.
- Compare full composed APNG canvases (with `BlendOp`/`DisposeOp`) in `apng_corpus_frame_comparison` with zero tolerated mismatches.
- Refuse contradictory native `cICP` or job ICC profiles against active pixel color, preserve job ICC/CICP on APNG animation encode, and write minimal `eXIf` for field-only orientation.

### Performance

- Zero-copy strided `decode_into_*` fast paths and fused SIMD unfiltering; single-IDAT tail-of-buffer inflate for expanding formats; ARM64 single-pixel row SIMD bypass.
- Reuse `zenflate` compressors across filter screening and Phase 4 recompression; run `debug_check_roundtrip` only in debug builds; respace efforts 1–15 on `CompressionLevel::png`; stream-only header reservation for effort-0 row encodes.
- APNG encoder layout preservation, fused RGBA opacity scan, and pooled scratch buffers; small images automatically encode single-threaded even when threading is enabled.

## [0.1.4] - 2026-04-17

### Performance
- Skip the second full-file chunk scan that the zencodec decode path used
  to perform for `PngProbe` construction. `PngProbe::from_info` now builds
  the probe from decoder state in ~25 ns instead of re-parsing every chunk
  (~85 ns mean, ~635 ns on PNGs with many text chunks — ~17x speedup on
  that worst case). (e5075da)
- Use `memchr` to locate null-terminators in `tEXt`/`zTXt`/`iTXt` chunk
  keywords instead of byte-by-byte scans. (04424ea)

### Added
- `PngProbe::from_info(&PngInfo)` constructor for building a probe from
  decoder-produced metadata with no extra I/O. (e5075da)
- `PngInfo::palette_size`, `PngInfo::compressed_data_size`, and
  `PngInfo::creating_tool` fields, populated as chunks are walked. (e5075da)
- Set `ColorAuthority::Cicp` on the output descriptor when a valid `cICP`
  chunk is present, so downstream consumers can prefer cICP over
  sRGB/gAMA/cHRM/iCCP signaling. (ca1c39e)
- Accept `RGBX8_SRGB` and `BGRX8_SRGB` descriptors in encode dispatch; the
  padding byte is stripped and the pixels route through the 3-channel RGB
  encode path (one-shot and streaming `push_rows`). (6c17bc6)
- Promote the output descriptor's `AlphaMode` from `Straight` to `Opaque`
  when decode synthesizes alpha for a source without an alpha channel
  (color_type 0/2, or color_type 3 without `tRNS`) in the
  `negotiate_and_convert` path. (ed50281)

### Changed
- Migrate internal `ThreadingPolicy` usage to the `is_parallel()` helper
  from zencodec 0.1.18; use `Sequential`/`Parallel` in place of the
  deprecated `SingleThread`/`Unlimited` variants. (67f0545)
- Refresh the fuzz lockfile to pull `zenpixels-convert` 0.2.8 (with
  `linear-srgb` 0.6.10), alongside `zencodec` 0.1.18 and `zenpixels` 0.2.8.
  (e2ca86c)

### Fixed
- Silence i686 unused-import warnings emitted by `archmage`'s
  `#[autoversion]` proc-macro on `target_arch = "x86"`, while keeping
  x86_64/aarch64/wasm32 strict. (5f1490e)

## [0.1.2] - 2026-04-01

### Streaming Encode (zencodec `Encoder` trait)

- **`push_rows()`/`finish()` streaming API** — encode PNG data incrementally
  without holding the entire decoded image in memory at once.
- **Effort 0: true streaming** — rows emit stored DEFLATE blocks on arrival.
  No intermediate pixel buffer. Peak memory ~1x output size.
- **Effort 1: pre-filtered streaming** — Paeth filter applied per-row on arrival,
  compressed in `finish()`. Peak memory ~2x image (filtered + compress_bound).
- **Effort 2+: buffered** — raw pixels accumulated, full encode in `finish()`.
  Equivalent to one-shot `encode()`.

### Encoding

- 32-effort compression pipeline (effort 0–200) with named presets from
  `None` through `Minutes`
- 4-phase progressive engine: screen → refine → brute-force → recompress
- 9 filter strategies (5 single + 4 adaptive heuristics)
- BruteForce and BruteForceFork per-row filter selection
- Beam search filter optimization
- Transparent pixel zeroing for RGBA
- Auto-indexed encoding via `encode_auto()` with pluggable quantizer backends
  (zenquant, imagequant, quantette) and perceptual quality gates (MaxDeltaE,
  MaxMpe, MinSsim2)
- APNG encoding with 6-way dispose/blend optimization and temporal palette
  consistency
- Metadata preservation (sRGB, gAMA, cHRM, cICP, iCCP, eXIf, XMP)
- 16-bit and float input via `bytemuck` + `linear-srgb` SIMD batch conversion

### Decoding

- Streaming row-by-row decode for non-interlaced PNGs
- Adam7 interlaced decode
- SIMD-accelerated unfiltering (Sub, Up, Avg, Paeth) via archmage dispatch
- APNG frame decode with `with_start_frame_index` support
- Configurable checksum verification (CRC-32, Adler-32) — skipped by default
- `PngProbe` with `SourceEncodingDetails` (compression analysis, creating tool
  detection, bits-per-pixel, palette size)
- `PngLimits` for pixel count, memory, output size, and frame count enforcement

### Robustness

- Fuzz targets for decoder
- Validated against 47,366-image corpus (zero pixel mismatches vs `png` crate)
- Overflow-safe IHDR computation (wasm32-safe)
- Non-panicking error paths (`Result` over `.expect()`)
- `ResourceLimits` enforcement for output size, input size, and APNG frames
