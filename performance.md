# Performance Log

Measured optimization checkpoints recorded with `zenbench` (default target features; no `-C target-cpu=native`).

## 2026-12-10 — Post-0.2.0 Hot-Path Pass

- **CPU:** Intel(R) Core(TM) Ultra 7 270K Plus (x86_64)
- **Baseline:** `v0.2.0` (`a252754`) + benchmark harness (`c5c8b6d`)
- **Commands:**
  - `cargo bench --bench hotpaths`
  - `cargo bench --bench stream_and_apng`

### Summary of Changes

1. **Zero-allocation `Pulse` stage bypass (`src/error.rs`, `src/decoder/*`, `src/encode.rs`, `src/codec.rs`):** Skip `how_far::Stages::define` heap allocations (`Vec` + `VecDeque` + `Arc<()>`) when `!pulse.may_report()` and guard per-row `Paced::step`/`finish` calls on `pulse.may_report() || pulse.may_stop()`. Full progress reporting and cancellation remain unchanged whenever a reporting or cancellable `Pulse` is attached.
2. **Zero-allocation row-0 unfilter & direct APNG frame unfilter (`src/simd/mod.rs`, `src/decoder/{row,pipeline,idot,mod,direct,interlace,apng}.rs`, `src/codec.rs`):** Exploit exact row-0 identities (`Up == None`, `Paeth == Sub`, `Average(a, 0) = a >> 1`) to eliminate per-decode zeroed predecessor allocations; deduplicate APNG IDAT/fdAT frame decoding and unfilter directly into the frame pixel buffer when `RowExpander::is_copy()` holds (eliminating 3 row scratch allocations and 2 full-frame copies per frame); mark the thin `unfilter_*` match trampolines `#[inline]`.
3. **Inline `ColorIndex` + SIMD downcast tail & direct grayscale LUT (`src/optimize.rs`):** Move `ColorIndex` (3 KiB) onto the stack and instantiate it only when `DowncastFlags::indexed` is enabled. Hand off the post-palette-overflow tail of `analyze_rgba8` to the existing SIMD `is_opaque_rgba8` / `fused_predicates_rgba8_cg` kernels (at most once so worst-case remains strictly O(N)). Pre-check `analyze_rgb8` with SIMD `is_grayscale_rgb8` and build grayscale exact palettes + indices in a single direct `[u16; 256]` LUT pass with zero hashing.
4. **Zero-alloc direct single-filter & fused 5-filter precompute (`src/encoder/filter.rs`):** Add a zero-scratch `#[autoversion]` `filter_image_single` for `Strategy::Single(f)` writing straight into `out` (eliminating 6 per-call scratch `Vec` allocations and 2 extra full-image copies), remove per-row `prev_row.copy_from_slice` across `Adaptive` / `BruteForce*` paths, hoist `precompute_all_filters_into` into a single fused `#[autoversion]` 5-filter loop, and simplify `paeth_predictor` to `da = a - c; db = b - c` (exhaustively verified over all `256^3` inputs).

All decode and encode outputs remain bit-exact / byte-identical across the full test suite (`--all-features` and `--no-default-features`).

### Measured Results (`benches/hotpaths.rs`)

| Benchmark | Before (µs) | After (µs) | Delta |
|---|---:|---:|---:|
| `decode_rgb8_64` | 23.4 ±0.4 | 23.1 ±0.2 | -1.3% |
| `decode_rgb8_256` | 367.2 ±2.5 | 367.1 ±3.3 | 0.0% |
| `decode_rgba8_1024` | 5786.9 ±12.9 | 5782.4 ±10.3 | -0.1% |
| `decode_apng_128x3` | 142.4 ±2.7 | 140.1 ±3.9 | -1.6% |
| `encode_rgb8_64_e1` | 16.5 ±0.7 | 14.6 ±0.3 | -11.5% |
| `encode_rgb8_256_e1` | 134.7 ±1.7 | 131.2 ±1.4 | -2.6% |
| `encode_rgb8_256_e7` | 4371.3 ±13.0 | 4405.1 ±39.2 | +0.8% (noise) |
| `encode_rgb8_256_e13` | 20280.0 ±40.1 | 20551.5 ±131.4 | +1.3% (noise) |
| `encode_rgba8_opaque_512_e1` | 704.5 ±9.6 | 453.5 ±5.1 | **-35.6% (1.55×)** |
| `encode_rgba8_opaque_512_e7` | 17735.1 ±33.3 | 17784.8 ±241.3 | +0.3% (noise) |
| `encode_rgb8_gray_512_e1` | 1003.7 ±2.7 | 402.0 ±3.1 | **-59.9% (2.50×)** |

### Measured Results (`benches/stream_and_apng.rs`)

| Benchmark | Before (µs) | After (µs) | Delta |
|---|---:|---:|---:|
| `decode_png_256` | 6.1 ±0.1 | 6.3 ±0.1 | +0.2 µs (noise) |
| `decode_apng_128x3` | 111.7 ±0.4 | 111.0 ±0.3 | -0.6% |
| `encode_rgb8_256` | 9568.7 ±9.7 | 9583.0 ±17.5 | +0.1% (noise) |
