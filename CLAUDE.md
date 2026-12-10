# zenpng

PNG encoder/decoder with SIMD-accelerated unfiltering and zenflate decompression.

## Architecture

- `src/chunk/` — PNG chunk parsing, iteration, writing
  - `mod.rs` — PNG_SIGNATURE, ChunkRef, ChunkIter (zero-copy chunk iteration)
  - `ihdr.rs` — Ihdr struct, parsing, validation
  - `ancillary.rs` — PngAncillary (PLTE, tRNS, gAMA, sRGB, cHRM, cICP, iCCP, eXIf, XMP, acTL)
  - `write.rs` — write_chunk() with CRC computation
- `src/decoder/` — PNG decode pipeline
  - `mod.rs` — decode orchestration (probe_png, decode_png, PngInfo construction) + all tests
  - `row.rs` — IdatSource, RowDecoder (streaming row-by-row decompress + unfilter)
  - `postprocess.rs` — `RowExpander` (built once per image: palette/sub-byte lookup tables, tRNS, 16-bit byte swap; expands raw rows straight into the output buffer), `OutBuf`, build_pixel_buffer/build_pixel_data
  - `interlace.rs` — Adam7 pass constants, decode_interlaced
  - `pipeline.rs` — two-thread decode (inflate on a second thread, unfilter/expand on the caller's) for non-iDOT, non-palette images above a per-format, per-target size (`pipeline_min_bytes_for`, from `benchmarks/decode_pipeline_crossover_2026-10-08.md`: x86_64 1.7-10 MiB of filtered data, other targets 6.75-28 MiB) when `max_threads != 1`
- `src/encoder/` — PNG encode pipeline
  - `mod.rs` — CompressOptions, PhaseStat/PhaseStats, write_indexed_png, write_truecolor_png
  - `filter.rs` — Filter strategies (Single, Adaptive, BruteForce, BruteForceBlock)
  - `compress.rs` — Progressive 4-phase compression engine
  - `metadata.rs` — PngWriteMetadata, chunk serialization (gAMA, sRGB, cHRM, iCCP, cICP, etc.)
- `src/simd/` — SIMD-accelerated unfiltering (Sub, Up, Avg, Paeth)
- `src/decode.rs` — Public decode API facade
- `src/encode.rs` — Public encode API facade
- `src/error.rs` — Error types
- `src/codec.rs` — zencodec trait integration

### Animation correctness (2026-09-27)

`ApngDecoder::next_frame` returns **raw rectangles**. Both public decode routes
must pass them through `ApngCompositor`, including frames skipped before the
requested start index. Do not return a raw subframe as a displayed canvas.
`tests/integration/animation_compositing.rs` authors 8/16-bit containers with
native zenpng-compressed pixels and hand-derived expected canvases, covering
disposal, blending, an excluded default image, and frame skipping.

The animation adapter stores exact rational delays and RGBA8 or big-endian
RGBA16 frames. The 16-bit encoder uses delta rectangles with SOURCE/NONE; the
existing six-way optimizer is 8-bit-specific. Encode still buffers all input
frames and returns a complete output Vec; this is not a streaming writer API.

### Dependencies

- **zenflate** (`../zenflate`, path patch) — DEFLATE compression and decompression, including the PNG strip API in `zenflate::png`
- **archmage** — SIMD dispatch framework (`#[arcane]` entry points, `#[rite]` inlined helpers, `incant!` tier dispatch)
- **safe_unaligned_simd** — Safe wrappers for unaligned SIMD loads/stores

## SIMD Unfilter (`src/simd/`)

### Dispatch

Filters are per-row in PNG. `incant!` dispatches once per row to the highest available SIMD tier. Inner loops process all pixels. No per-pixel dispatch overhead.

### Filter Performance (real images, isolated micro-benchmark)

| Filter | bpp=3 (RGB) | bpp=4 (RGBA) | Notes |
|--------|-------------|--------------|-------|
| Paeth  | 1.60x       | 2.12x        | Branchless i16 predictor (SSE4.2/V2) |
| Sub    | ~1.0x       | 1.20x        | Sequential dependency limits gains |
| Up     | ~1.0x       | ~1.0x        | LLVM auto-vectorizes scalar equivalently |
| Average| ~0.95x      | ~1.0x        | bpp=3 SIMD was slower, reverted to scalar |

(x86 figures above are old and predate the const-generic fixed kernels.)

**ARM (Neoverse-N1, `benches/unfilter_tiers.rs`, 2026-10-06, vs the fixed
kernels):** NEON wins Sub bpp=4 (2.06×), Avg bpp=4 (2.66×) and Paeth bpp=4
(1.31×); the fixed kernel wins Sub bpp=3 (1.26×) and Paeth bpp=3 (1.09×); Up is
autovectorised scalar (NEON kernel 0.66×). Production routing follows those
numbers. `benchmarks/unfilter_tiers_arm_2026-10-06.txt`. (The 2026-05-29 notes
measured NEON against the pre-fixed-kernel scalar path.)

### Pixel sizes without SIMD kernels

Every pixel size without a SIMD kernel (see tier table) uses the const-generic kernels in `src/simd/fixed.rs`
(`sub::<N>`, `avg::<N>`, `paeth::<N>` over `[u8; N]` chunks, dispatched by
`by_bpp!`). The Paeth predictor is per target: `paeth_minselect` (pairwise
minimum, image-png's non-x86 choice) on aarch64, `paeth_branchless` (stb) on
x86 and wasm32; both are checked exhaustively against the spec predictor over
all 2^24 inputs. Neoverse-N1 RGB8 Paeth row: 13.2 -> 9.8 us with min-select.

### SIMD Tier Assignments

- **Paeth**: bpp=4 `[v2, neon]`; everything else fixed kernel
- **Sub**: bpp=4 `[v1, neon, wasm128]`; everything else fixed kernel
- **Up**: `[v3, v1, wasm128]`; aarch64 uses the autovectorised scalar loop (a NEON kernel ran at 0.66× of it and was removed)
- **Avg**: bpp=4 `[v1, neon]`; everything else fixed kernel

Removed 2026-10-06 because the fixed kernel matched or beat them: x86/NEON/SIMD128
bpp=3 Sub and Paeth, SIMD128 bpp=4 Paeth and Avg, NEON Up
(`benchmarks/unfilter_tiers_{x86,arm}_2026-10-06.txt`, `benchmarks/unfilter_wasm_2026-10-06.txt`).
Open: on wasm32 the bpp=3 Paeth fixed kernel runs 827 MB/s in a `+simd128` build
but 1447 MB/s without it (LLVM vectorises the 3-lane pixel poorly); i32 math was worse.

### Codegen Patterns

For bpp=3 (3-byte pixels), use `copy_from_slice` for stores:
```rust
// GOOD: single bounds check, compiles to word+byte store
let val = (_mm_cvtsi128_si32(result) as u32).to_le_bytes();
row[i..i + 3].copy_from_slice(&val[..3]);

// BAD: 3 bounds checks + stack spill
row[i] = bytes[0];
row[i + 1] = bytes[1];
row[i + 2] = bytes[2];
```

AVX-512 V4 masked stores (`_mm_mask_storeu_epi8`) were tested for bpp=3 — no improvement over V2/V1 paths.

### Profiling Results

- **Callgrind** (old, single Paeth-heavy image): Paeth scalar = 36.8% of instructions; SIMD Paeth = 15.0% (2.5x reduction).
- **Callgrind, 2026-10-05** (imazen-26 image 9097 after the RowExpander/fixed-kernel work): zenflate
  `StreamDecompressor::fill` is ~70% of instructions. Inflate, not unfiltering, is now the decode
  bottleneck. `examples/inflate_bench.rs` measures fdeflate (what image-png uses) 1.04–1.6× faster than
  zenflate streaming on PNG IDAT data; closing that gap is a zenflate change. (An earlier note here
  claimed "zenflate inflate = 0.5%"; that was wrong for any compressed image.)
- **Cachegrind**: L1 data miss rate 2.1%, LL near zero. Unfilter is cache-friendly.
- **Heaptrack**: ~7 heap allocations per decode call. No per-row allocations.
- **Buffer alignment**: Standard `Vec<u8>`, unaligned SIMD loads. Not worth aligned allocation (4-byte loads rarely cross cache lines, Up is 0.3% of instructions).

## Development

### Benchmarking

```bash
cargo run --release --example decode_bench --features _dev [-- /path/to/image.png]
```

Default test image: `frymire-srgb.png` (RGB, bpp=3). Also test with RGBA images for bpp=4 paths.

The `_dev` feature enables `archmage/testable_dispatch`, allowing `Sse2Token::dangerously_disable_token_process_wide(true)` to force scalar fallback even for compile-time guaranteed SSE2.

### Comparing against image-png

`benches/vs_png.rs` (zenbench) decodes and encodes against image-rs/image-png
main (pinned git rev in `[dev-dependencies] png_main`) and asserts both decoders
produce identical 8-bit output before timing. Inputs come from
`ZENPNG_BENCH_DIR`, named `<id>_<format>_<longedge>.png`:

```bash
ZENPNG_BENCH_DIR=~/tmp/mtpng/bench_in taskset -c 2 cargo bench --bench vs_png --features _dev -- --group=decode
```

Results: `benchmarks/vs_png_*.{txt,meta}`. ARM NEON vs scalar per filter:
`cargo bench --bench unfilter_tiers --features _dev` (aarch64 only).

### Testing

```bash
cargo test --features _dev     # all tests including SIMD tier permutations
cargo test -- simd             # SIMD tests only
```

Each filter has `for_each_token_permutation` tests that verify byte-exact match against scalar reference at all dispatch tiers.

**32-bit (`usize` = u32) coverage.** CI runs `cross test --target
i686-unknown-linux-gnu` and `cargo test --lib --target wasm32-wasip1`. Locally,
i686 *test* builds need a 32-bit C toolchain for the `libdeflater` dev-dep
(`cargo clippy --target i686-unknown-linux-gnu --lib` still typechecks the
library); the runnable 32-bit proxy is wasm32:
`CARGO_TARGET_WASM32_WASIP1_RUNNER="wasmtime --dir ." cargo test --lib --target wasm32-wasip1`.
Size math derived from an IHDR must be checked and bounded by
`alloc_util::alloc_len` / `stream_capacity` (`isize::MAX`, the `Vec` ceiling):
a gray8 row at the PNG max width is exactly `isize::MAX` bytes on 32-bit, so
`stride * 2` wrapped there (2026-08-27, `huge-ihdr-gray8-2147483647sq.png`).
Gate width-specific expectations with `#[cfg(target_pointer_width = ...)]`
test pairs, not a runtime `cfg!()` branch — an out-of-range `usize` literal in
the dead branch is still a compile error.

## Decode Checksum Options

Checksums are **skipped by default** for maximum decode speed.
- `PngDecodeConfig::default()` / `none()` / `lenient()` — skip both CRC-32 and Adler-32
- `PngDecodeConfig::strict()` — verify both CRC-32 and Adler-32
- `skip_decompression_checksum: bool` — skip Adler-32 verification (default: true)
- `skip_critical_chunk_crc: bool` — skip CRC-32 verification (default: true)

When CRC is skipped, computation is entirely elided. When Adler-32 is skipped
in the streaming path, zenflate still computes it but tolerates mismatches
(emits `DecompressionChecksumSkipped` warning). The stored-block fast path
skips Adler-32 computation entirely.

With Adler-32 verification on, every row loop (serial, interlaced, APNG frame,
codec streaming) calls `RowDecoder::finish_stream` / `drain_stream` after the
last row so the zlib footer is reached even when the image ended earlier
(trailing data, large inflate buffer). Regression test:
`strict_decode_verifies_adler_after_last_row`.

## Compression Effort Design

Effort 0-30: standard pipeline. Effort 31+: full pipeline + FullOptimal.
`Compression::Effort(u32)` for fine-grained control, or named presets. The
ladder was rebuilt 2026-10-06 from Pareto sweeps against image-png main,
zune-png and lodepng (`benchmarks/pareto_*_2026-10-06.*`); levels are Zl::G(n)
= `CompressionLevel::new(n)` or Zl::P(n) = zenflate's PNG ladder `png(n)`
(png(1..9) hash/runs, png(10..18) lazy with input-derived blocks, png(19..22)
near-optimal ramp, png(23+) = new(23+) sharing block ends and the runs guard; zenflate a26c4b9, merged to main as 426cbef).

| Effort | Preset | Screen | Then | Fallbacks |
|--------|--------|--------|------|-----------|
| 0 | None | — | stored | — |
| 1 | Fastest | Paeth | final at png(1) | no |
| 2-5 | Turbo=2 | Paeth+MinSum at png(1), top 1 | png(2/4/6/8) | no |
| 6-7 | Fast=7 | Paeth+MinSum at png(1), top 1 | png(10/12) | yes (→png(9)) |
| 8-10 | | None+Paeth+MinSum at png(4), top 1 | png(12/14/16) | yes |
| 11-15 | Balanced=13 | None+Paeth+MinSum at png(10), top 1 | png(17/19/24/25/26) | yes |
| 16-19 | Thorough=17, High=19 | None+Paeth+MinSum at png(10), top 1 | png(26)[,28[,30]] + BF (3,1)[,(5,1)] | yes |
| 20-30 | Aggressive=22, Intense=24, Crush=27, Maniac=30 | 9 heuristics at png(10), top 3 (5 at e27, 9 at e30) | png(26,28,30) + BF; then recompress (e21), fork (e22), beam (e23), full BF set (e24), fork 15 + beam 15 (e25), adaptive fork (e26), block BF (e28-29) | yes |

Strategies, top-k, screen level, refine levels and the
brute-force/fork/block/beam sets only grow from rung to rung
(`ladder_searches_are_nested`). Brute force compresses at `zenflate_effort` =
png(26) from e15 up so it is identical across rungs.

**Why None joins the screen at e8.** On line art, documents and screenshots
unfiltered rows keep long repeats: None is 4-21% smaller than the
Paeth/MinSum winner at png(26) (7007, 5207, 5307, 8007, 8107), but png(1)'s
runs-only parse ranks it 5th-9th of the nine strategies. Screening
None+Paeth+MinSum at png(4) (e8-e10) or png(10) (e11+) instead of
Paeth+MinSum at png(1) is 1.3-2.2% smaller (mean per-image ratio, 91 images, 64-1024 px)
for +3-35% time at the same refine level, and the rungs it replaced were off
the Pareto front. Screen-level changes are not strict nesting: e7→e8 is larger
on 4 of 91 images (max +1.95%, 5207_rgba8_256) where png(4) ranks a filter
first that png(12) doesn't. Also refining the png(1) pair's winner (the
"investigate: refine lower rungs' screen winners (anchors)" commit, reverted
right after it) removed those inversions but cost +19-38% time at e8-e19,
which put every anchored rung behind the next unanchored one.

**zenflate levels (a26c4b9, 2026-10-07; main 52af148 made png(19..26) ~13% faster with identical output, so e12-e19 run 7-13% faster at 1024 px, `benchmarks/pareto_x86_encode_2026-10-07.md` final section).** On 91 images (None+Paeth+MinSum
screened at png(10), single refine level, i265 P-core) relative to png(17):
png(18) 1.00x time / 0.9988 size, png(19) 2.20x / 0.9712, png(20..23)
2.27-2.37x / 0.9684-0.9639, png(24) 2.57x / 0.9611, png(25) 2.86x / 0.9587,
png(26) 3.59x / 0.9548. Nothing lands between png(18) and png(19), so
e11 -> e12 is a 2.35x step. Against 8b8cf0f, png(24..26) are ~0.3% larger
and the old png(19) point (3.37x png(17), 1.06% smaller than the new
png(19)) is gone: Balanced (e13, png(24)) keeps the old size at +6% time.
Adjacent png(19..25) invert on a few images (max +0.38%, 9227_rgb8_64 at
png(24) -> png(25), i.e. e13 -> e14).
The e15 -> e16 step (2.15x, -0.65%: brute force BF(3,1)) has no cheaper
point between: refining also at png(28) costs 1.88x for -0.26%, png(28)+(30)
2.85x for -0.37%, top-2 refinement 1.77x for -0.10% (91 images, 2026-10-07).

Measured per-image monotonicity (91 images incl. gray/palette/16-bit,
64-1024 px, `examples/roundtrip_sweep.rs`): every step e1..e17 within 0.06%
except e7→e8 (screen switch, above) and e13→e14 (+0.381%, png(24) →
png(25)), on zenflate a26c4b9. The e3→e4 palette inversion (+0.224% on
1207/6807 pal8, png(4) → png(6) on identical filtered bytes) is fixed in
zenflate main 1817ce8: png(3..9)'s runs guard parses like png(2), so e2-e5
now give identical bytes on those two images. e19..e30 (45 RGB8/RGBA8 images): see
CHANGELOG; Phase 4 recompresses only the 3 smallest Phase 2/3 candidates, so
e30's wider top-k can displace the one whose NearOptimal pass would have won
(e29→e30 +0.195% on 9227_rgb8_256 before the png(10) screen; 0 inversions
e19..e30 after it).

**Upper ladder (rebuilt 2026-10-07).** One component at a time on top of
e19 (45 RGB8/RGBA8 images at 64/256 px, geomean, E-core time ratios):
recompress -0.28% for 1.53x, heuristic top-3 screen -0.22% for 1.99x, beam
10:3 -0.11% for 1.92x, fork 10 -0.09% for 1.34x, full BF set -0.07% for
2.41x, block BF 5:1 -0.04% for 15.4x, adaptive fork 0.00% for 1.31x, top 9 =
top 3 at 4.5x. Rebuilt in that order: e21 is -0.43% at 2.5x e19's time and
e25 -0.52% at 6.7x, where the previous e24 was -0.32% at 19.7x and e30
-0.54% at 39x. Inversions e19..e30: only e23→e24 (5 images, max +0.076%;
Phase 4 recompresses the 3 smallest candidates, and the full BF set changes
which those are).

### Effort 31+ tiers

| Tier | Effort | Pipeline | Recompressor |
|------|--------|----------|-------------|
| Extended | 31-45 | Full e30 pipeline + FullOptimal | Built-in zenflate `FullOptimal` (3→15+ iters, `Checkpoint` + `TimeBudget`) |
| Medium | 46-60 | Full pipeline + BF + FullOptimal | Built-in zenflate `FullOptimal` (exact cost scoring from e60, `Checkpoint` + `TimeBudget`) |
| Full | 61+ | Full Maniac + all BF variants | Built-in zenflate `FullOptimal` (up to 184 iters at e200, `Checkpoint` + `TimeBudget`) |

E31-45 runs the complete e30 pipeline (screening, refinement, BF, BFF, beam)
plus FullOptimal recompression. This guarantees monotonicity vs e30 while
adding iterative forward DP for further compression. Previously used a
lean BFF-only pipeline, but benchmarking showed it regressed on 49% of images
due to correlation mismatch between BFF's Greedy-eval filter selection and
FullOptimal's compression.

### 4-phase pipeline (`src/encoder/compress.rs`)

`EffortParams::from_effort()` maps effort → all pipeline parameters:

1. **Phase 1 — Screen**: Apply filter strategies, compress at `screen_effort`
   (png(1) for e1-e7, png(4) for e8-e10, png(10) from e11). Effort 1: screen
   IS the final pass.
2. **Phase 2 — Refine**: Top-K candidates re-compressed at `refine_efforts` via
   `try_compress_with_fallbacks()` (fallback chain when `fallbacks`).
3. **Phase 3 — BruteForce**: Per-row brute-force filter selection (effort 16+),
   fork (22+), beam (23+), adaptive fork (26+), block (28+).
4. **Phase 4 — Recompress**: NearOptimal (`CompressionLevel::new(30)`) from
   effort 21; built-in zenflate `FullOptimal` (`CompressionLevel::png(effort)`)
   from effort 31+ (`zenzop` retired; `zopfli = []` is a deprecated compatibility
   no-op). Uses zenflate's lazy `Checkpoint` co-optimization with deterministic
   stagnation pruning, thread-schedule-deterministic zero-copy incumbent
   skipping, and cooperative `TimeBudget` / deadline `CheckpointAction::Finish`.

Efforts without phase 3/4 (1-15) run phases 1-2 per ~512 KiB strip
(`compress_strips`) whenever the image spans two or more strips, on worker
threads when allowed and in order on the caller's thread otherwise: the
bytes never depend on the thread count (`tests/thread_determinism.rs`).
Filters are chosen over the whole image: each strip refines the image-wide
top-k plus its own screen winner, and the screen-level output stays a
candidate (`global_strip_selection_never_loses_to_per_strip`). Strip
streaming (`push_rows`) chooses per strip. With `iDOT` segments requested,
segments come straight from those strips (`compress_segmented`). Size cost
vs one whole-image stream: `benchmarks/strip_layout_sizes_2026-10-08.md`.

**Thread rules** (`parallel` defaults to true; bar: >= 1.5x at >= 0.5
efficiency, `benchmarks/encode_threads_2026-10-08.md`, i265 + Neoverse-N1):
`strip_threads` (e1: a thread per 6 strips from 12, max 4; e2-4: per 2
strips from 6; e5-15: per strip), e16-19 and e24+ one thread, e20-23 at
most 3, under 512 KiB one thread (all in `compress_filtered`). Every
threaded phase runs on `par_map`/`run_strips` work queues capped by
`max_threads` (before 2026-10-08, e16+ phases spawned a thread per
strategy/candidate regardless). `_dev` `ZENPNG_THREAD_RULES=off` disables
the rules for scaling sweeps; `benches/pareto.rs` needs
`ZENPNG_PARETO_MAX_WALL` for slow arms (zenbench's 120 s per-group wall
clock otherwise reports 0 rounds).

### Filter strategy sets (`src/encoder/filter.rs`)

- **PAETH_MINSUM** (2): Paeth, Adaptive(MinSum) — efforts 2-7, screened at
  png(1). MinSum alone was up to 13% larger than Paeth on bi-level scans.
- **NONE_PAETH_MINSUM** (3): + None — efforts 8-19, screened at png(4) (8-11)
  or png(10) (12-18); see "Why None joins the screen".
- **HEURISTIC** (9): all 5 Singles + Adaptive(MinSum, Entropy, Bigrams, BigEnt)
  — effort 20+, screened at png(10).

### Filter precomputation optimization

When multiple strategies share the same 5 PNG filter variants (Single/Adaptive),
all 5 are computed once via `precompute_all_filters()` and shared across strategies
via `filter_image_from_precomputed()`. Capped at 64 MiB. Saves 5× filter passes
per additional adaptive strategy. Result: 2-3x screening speedup at effort 5+.

### Sparse heuristic tracking

`HeuristicScratch` tracks which buffer entries were modified:
- `bigrams_score`: sparse word tracking → reset only touched entries (no 8KB fill(0))
- `bigram_entropy_score`: sparse key tracking → compute entropy only on nonzero entries,
  reset during computation (no 256KB fill(0) or 65536-entry iteration)
- `new_universal()`: pre-allocates for BigEnt (the largest heuristic), reusable across all

### Monotonicity

Higher effort must never produce larger output. Two mechanisms: nested
searches (above), and zenflate's `CompressionLevel::monotonicity_fallback()`
chain, followed when `EffortParams.fallbacks` is set (png(10..18)→png(9),
png(19..)→png(18), general ladder Lazy2→Lazy→Greedy→FastHt). png(1..9) only
widen the search, so e1-e5 skip the chain. `try_compress_with_fallbacks()`
compresses each level of a candidate once (tiers share chains).

### Filter performance (measured, effort_timing.rs)

| Filter type | Screenshot (RGBA 1356×1132) | Photo (RGB 512×512) |
|------------|---------------------------|---------------------|
| Single (None/Sub/Up/Avg/Paeth) | 275-519 MP/s | 350-650 MP/s |
| Adaptive(MinSum) | 86-171 MP/s | 100-200 MP/s |
| Adaptive(Entropy) | ~80 MP/s | ~120 MP/s |
| Adaptive(Bigrams) | ~60 MP/s | ~90 MP/s |
| Adaptive(BigEnt) | **3 MP/s** | **1 MP/s** |

At low effort, filter cost dominates (89% of screening time on screenshots).
Turbo zenflate compress costs 1.6-3.4ms per strategy — negligible next to filters.

## Pending Encoder Optimizations

### Transparent pixel zeroing
Implemented in `compress_filtered()`. For 8-bit RGBA rows only, zeroes RGB channels of
fully-transparent pixels (`alpha == 0 → [0,0,0,0]`) before filtering/compression.
Quick `has_any_transparent_pixel()` scan avoids copying when no transparent pixels exist.
Creates runs of identical bytes that compress significantly better. No visible-pixel
impact, but the RGB bytes under `alpha == 0` are NOT preserved even in lossless mode
(documented on `encode_rgba8` and in the README; no `exact`-style opt-out exists yet).

Eligibility is keyed on `RowFormat { bpp, rgba8 }` (built via `RowFormat::from_png(
color_type, bit_depth)` / `::truecolor8(bpp)` / `::INDEXED`), NOT on `bpp == 4` —
GA16 is also 4 bytes/pixel and was corrupted by the old gate (see Known Issues).
Paths that skip it: effort 0 (stored blocks) and the zencodec `push_rows` effort-1
pre-filtered streaming path (`codec.rs` `PreFilteredState`), which store rows as
supplied — so buffered vs streaming encodes of the same RGBA8 input can differ in
the hidden RGB under `alpha == 0`.

### Auto-indexed encoding
`encode_auto()` and `encode_apng_auto()` quantize via any `Quantizer` backend and check a
`QualityGate` to decide indexed vs truecolor. Three gate types:

| Gate | Scale | Good default | Meaning |
|------|-------|-------------|---------|
| `MaxDeltaE(0.02)` | 0.0 – ∞ | 0.02 | Mean OKLab ΔE (lower = stricter) |
| `MaxMpe(0.008)` | 0.0 – ∞ | 0.008 | Masked perceptual error calibrated to butteraugli/SSIM2 |
| `MinSsim2(85.0)` | 0 – 100 | 85.0 | Estimated SSIMULACRA2 score (higher = stricter) |

`AutoEncodeResult` exposes `quality_loss` (OKLab ΔE), plus optional `mpe_score`,
`ssim2_estimate`, `butteraugli_estimate` (populated when `MaxMpe`/`MinSsim2` gate used).

APNG indexed path uses `build_palette_rgba()` for a shared palette across all frames,
then `remap_rgba_with_prev()` for temporal consistency (static pixels get identical
indices across frames, eliminating flicker). Delta regions are computed on index buffers
directly (1 byte/pixel) rather than RGBA pixels. `encode_apng_auto()` checks the quality
gate per frame and bails to truecolor if any frame fails, reporting worst-case metrics.

### 6-way APNG dispose/blend optimization
Implemented in `src/encoder/apng.rs`. Evaluates all 6 dispose/blend combinations
(3 dispose × 2 blend) per frame using greedy 1-step lookahead. For each frame:
1. Build SOURCE and OVER candidate subframes
2. Trial-compress both at effort 2 (Paeth + Turbo, ~5ms each)
3. For each of 3 dispose options, evaluate next frame's best candidate
4. Pick (dispose, blend) minimizing current_size + next_frame_best_size

Active when effort > 2 and >1 frame. Per-frame overhead: ~8 trial compressions × ~5ms.
Canvas state tracks compress_filtered's transparent pixel zeroing via
`zero_transparent_rgb_region()` to maintain decoder/optimizer consistency.
BLEND_OP_OVER safety: `can_use_over_truecolor/indexed()` verifies all changed pixels
have target_alpha==255 or canvas_alpha==0.

### APNG color type downconversion (not yet implemented)
zenpng hardcodes RGBA8 (`color_type=6`) for all APNG truecolor output. apngasm's
`downconvertOptimizations()` analyzes all frames and reduces to the minimal color type:

- **RGBA → RGB** when all pixels are fully opaque (25% raw data reduction)
- **RGBA → Grayscale** when all pixels are gray + simple transparency
- **RGBA → GrayAlpha** when all pixels are gray but need alpha
- **RGBA/RGB → Palette** when ≤256 unique colors across ALL frames (no quantization)
- **Palette cleanup**: remove unused entries, sort by alpha then frequency

The RGBA→RGB case alone is significant — most animations are fully opaque, and dropping
the alpha channel saves 25% before compression even starts. Implementation: scan all frames
for `alpha < 255`, if none found emit as RGB (color_type=2). For grayscale detection, check
`r == g == b` on all pixels. For exact-palette, count unique colors across all frames.

### APNG duplicate frame merging (not yet implemented)
apngasm's `duplicateFramesOptimization()` detects consecutive identical frames and merges
them by summing delays (GCD-simplified fraction). Eliminates redundant frame data entirely.
Common in animations with "hold" frames. Simple pixel comparison + delay arithmetic.

### apngasm comparison (analyzed 2026-02-22)
apngasm uses zlib L9 (no zopfli/libdeflate), 2-strategy filter selection (DEFAULT vs FILTERED),
and no quantization (palette only when image already has ≤256 exact colors). zenpng already
dominates on per-frame compression: zenflate L12 > zlib L9, 9 heuristic + 3 brute-force
strategies, zenquant perceptual quantization. Optimizations worth adopting from apngasm:

1. ~~**Transparent pixel zeroing**~~ — done (compress_filtered)
2. ~~**6-way dispose/blend optimization**~~ — done (optimize_apng_truecolor/indexed)
3. **Color type downconversion** — RGBA→RGB when opaque (25% savings), grayscale detection
4. **Duplicate frame merging** — combine identical consecutive frames
5. ~~**Exact-palette detection**~~ — done (try_build_exact_palette)

## Apple `iDOT` parallel PNG

Implemented decode + encode; see `docs/IDOT_PARALLEL_PNG.md`. Layout: `u32 N`
then N×`{first_row, row_count, offset}` (offset from the iDOT chunk's length
field). Decoder: `src/decoder/idot.rs` (validate, work-queue workers, fallback
to serial on anything unproven), `src/affinity.rs` (Linux core-tier pinning).
Encoder: `src/encoder/segments.rs`. The parallel path must stay
byte-identical to serial — `tests/idot.rs` runs the codec-corpus `png-idot`
set (real Apple, Buchanan adversarial, 26 generated). Thresholds:
`idot::workers_for_bytes` (2 workers ≥ 2 MiB, +1 per 4 MiB). Bench:
`examples/idot_bench.rs`, `examples/idot_encode.rs` (`--features _dev`;
`ZENPNG_PIN`, `ZENPNG_IDOT_MIN_BYTES`, `ZENPNG_IDOT_TRACE` overrides).
zenflate is `[patch.crates-io]`'d to the sibling checkout `../zenflate` (imazen/zenflate#10, merged to zenflate main: `zenflate::png::{StripCompressor, StripDecoder}`, `CompressionLevel::png`) until released, in BOTH `Cargo.toml` and `fuzz/Cargo.toml` (separate workspace). CI clones zenflate main into `../zenflate` after every checkout step.
Apple ImageIO's own iDOT path is buggy (boundary Up/Avg/Paeth rows, gapped
tables, 1/2/4-bit gray); the encoder avoids all three. Mac tooling:
`tests/fixtures/idot/mac/` (`ssh mac`, macOS 27; `log` is a zsh builtin there,
use `/usr/bin/log`).

## Known Issues

- Exact HDR metadata: the generic whole-nit `ContentLightLevel` view truncates
  fractional nits and caps values at 65535. Native `PngInfo` and `EncodeConfig`
  now offer `content_light_level_raw` in PNG's u32 0.0001-nit units. Use it for
  faithful transcodes; the generic compatibility view remains unchanged.
  `just test-content-light-raw` checks native still/APNG paths and an independent
  PNG reader. No sample conversion is involved.

- **Fixed 2026-08-27 — GA16 corrupted by RGBA8 transparent zeroing.** The
  `compress_filtered` zeroing gate was `bpp == 4`, which 16-bit gray+alpha also
  satisfies; a GA16 pixel `[G_hi, G_lo, A_hi, A_lo]` with alpha low byte 0 had
  `G_hi, G_lo, A_hi` wiped (gray 0x1234 / alpha 0xFF00 → gray 0 / alpha 0x0000).
  Unreachable from the public API (no GA16 encode entry; `optimize_16bit` never
  emits GA16) but live at `write_truecolor_png(4, 16)`. Now keyed on `RowFormat`;
  regression tests `truecolor_png_ga16_alpha_low_byte_zero_roundtrips_byte_exact`
  and `..._rgba16_...` in `src/encoder/mod.rs`. If a GA16 encode entry point or
  `GrayAlpha16` encode descriptor is ever added, those tests are the gate.
- **Open (design, not a defect):** buffered RGBA8 encodes zero RGB under
  `alpha == 0`; the `push_rows` effort-1 streaming path does not. Both decode to
  the same visible image. Resolving it either way needs the `exact` knob decision.

## Known Bugs

- The non-WASM development comparison oracle must pin both libdeflater and
  libdeflate-sys to 1.25.2. A wrapper-only pin still admits sys 1.27, whose C11
  atomics fail MSVC without a C standard flag and whose BMI2 fastloop fails
  cross i686 GCC 5. Keep the original examples, test matrix and assertions;
  requalify both platforms before advancing this development-only pair.

- The zenpixels 0.5 PNG dependency cannot share the zenpixels 0.6 zencodec
  family: raster and HDR metadata types differ even when their names match.
  The root now requires pixel/convert 0.6 and pins the complete core family
  together. Keep independent image-png sample/carrier checks and controlled
  decoding, row planning, cancellation and storage-budget controls enabled.

- Native one-shot decode discarded sBIT when constructing shared decode details.
  The source claim now survives as the existing `SignificantBits` typed extension
  (`output.extras::<SignificantBits>()`). Coded depth stays unchanged, and the
  delivered integer grid is measured independently as `ExactDepth`; a claim
  alone never establishes exactness. Eight 8-/16-bit gray/RGB/alpha combinations
  exercise off-grid samples. Probe-only, push and animation detail transport are
  outside this focused one-shot qualification. `just significant-bits-check`.

- Fixed in metadata integration (2026-10-12): inventory compressed-stream
  cancellation re-queried the stop token and could lose a one-shot timeout.
  Preserve the first scanner cause; `every_stop_poll_retains_a_one_shot_timeout`
  exercises each actual poll through generic and dynamic jobs.
- Published-API audit (2026-10-12): encoder auto-trait losses and nine associated
  error-type changes already exist relative to 0.1.4. See
  `docs/metadata-api-audit.md` and the queued breaking changelog entries.

- Fixed 2026-10-12: a parallel zencodec job policy reset an explicit encoder
  `max_threads` cap to zero. It now preserves the cap; a sequential job limit
  still forces one worker. `encode_threading_policy_and_job_limits_preserve_worker_cap`
  covers both precedence directions.

- Fixed 2026-10-12: the expert-feature `parallel_field_applies` test asserted
  the old false default after parallel encoding became the default. The test
  now checks the current default and both override directions.

- Fixed 2026-10-12: the threading-defaults merge omitted `content_light_level_raw`
  from `EncodeConfig::default`, causing E0063. It defaults to `None`, matching
  the previous derived default. Library compilation exercises this initializer.

- Fixed 2026-10-12: the standalone fuzz workspace resolved released zencodec
  without the newly integrated animation timing API. Its patches now match the
  root git pins. `just check-fuzz-api` compiles all fuzz targets.

- Fixed 2026-10-12: common still encoding could infer descriptor CICP even with
  explicit ICC metadata, making PNG readers prioritize CICP over the supplied
  profile. Descriptor inference now requires no explicit ICC. Regression:
  `explicit_icc_is_not_overridden_by_descriptor_derived_cicp` with an independent
  PNG metadata reader.

- Fixed 2026-10-12: typed still/row encoding rejected GrayAlpha8/16 although PNG
  and the shared pixel descriptors represent both. Routing now retains two
  channels and native depth through the existing writer. Independent-reader
  regression: `gray_alpha_native_depth_and_strided_rows` (stored, prefiltered,
  strip modes, including GA16 alpha low-byte zero).

## Known Bugs: rewrite retention regression (fixed)

The shared contract test `rewrite_preserves_pixels_with_independent_png_reader`
failed before the XMP planner fix: `PreserveExact` removed the iTXt XMP carrier
unless editing was enabled. No-editor retention must copy the carrier unchanged;
editing and retention are separate decisions. The default stripping policy still
removes the carrier. Verified with image-png pixel decoding and packet presence.

### Typed refusal regression

The native unsupported-operation variant did not expose its shared cause through
`Error::source`. `exact_timing_refusal_survives_erasure` now tests this contract.

## Known Bugs: controlled PNG discovery (2026-10-25)

The first controlled adapter left gain-map presence unknown and the checked
transcoder correctly refused ordinary PNG input. Controlled final discovery now
scans recognized PNG chunks before marking absence. Gain-map carriers, unknown
extensions and trailing bytes refuse; no auxiliary image is silently discarded.
Scope and primary-source references are in docs/controlled-decoding.md.

## Known Bugs: GrayAlpha16 transfer (2026-10-25)

Fixed on the checked API review branch: both gray16+tRNS and gray-alpha16 used
the pixel element type's Unknown-transfer descriptor while other untagged PNG
integer layouts use the adapter's sRGB assumption. Native output_info, one-shot,
row and controlled paths now agree on GRAYA16_SRGB. Explicit cICP enrichment
still overrides it. Exact sample comparisons against image-png remain unchanged.

## Known Bugs: zencodec colour binding and row planning (fixed on native-preflight, 2026-10-27)

Reproduced on 7f13367f by `tests/source_color_binding.rs` (image-png reads cICP/iCCP and
samples): the adapter ignored `PixelSlice::color_context()`, inferred cICP from the
descriptor only in one-shot `encode_inner` (so `begin` + rows wrote Display P3 untagged),
gave f32 input no cICP, and accepted metadata contradicting an explicit sRGB context.
Now one `bind_color` runs for one-shot, `begin` and the first rows: context ICC → iCCP,
context/descriptor code points → cICP (sRGB untagged), f32 → primaries + sRGB transfer.
Job colour still labels pixels without an explicit context (pinned by
`explicit_icc_is_not_overridden_by_descriptor_derived_cicp`). zencodec's `plan_encode`
shares `prepare_rows` with `begin_declared`; `tests/row_planning.rs` compares them over 1,728
effort/geometry/colour/access/threading/downcast cells. Strip streaming needs
`DowncastFlags::none()` (downcast analysis is whole-image), so default configs stream only
at effort 0. Strip lag depends on the resolved worker count (host-dependent timing).
Planning measured with heaptrack (`docs/ENCODE_PLANNING.md`): no planned peak above the
prepared jobs', no strip workers. The same probe found effort-0 `begin` reserving the whole
stored file (12.6 MB at 2048x2048 RGB8) although its bytes stream; it now reserves the header.

## Known Bugs: checked policy enforcement (fixed on native-preflight, 2026-10-28)

Found while making the checked setters admit policy fields; each has a failing-first test.
- `allow_icc: false` stripped the profile from the APNG info but the frame decoder still
  attached it to every frame's colour context
  (`decode_policy::metadata_gates_hold_for_apng_frames_and_their_colour_context`).
- `allow_truncated` was never read: a file cut after its pixel data decoded in full and lost
  the chunks after it (eXIf, iTXt XMP, text), and the streaming, push, incremental and APNG
  routes started before reaching a cut. With `allow_truncated: false` every route walks the
  chunk lengths first (`check_truncation_policy`) and refuses before any decoder starts
  (`decode_policy::refusing_truncation_stops_every_route_before_any_effect`).
- `embed_icc: false` wrote ICC-only Display P3, Rec. 2020 or unidentified-profile pixels
  untagged (read back as sRGB). It now refuses unless a remaining cICP (native or plan) has
  the same meaning (`encode_carrier_policy`).
- A colour context profile is authoritative: under `embed_icc: false` it gets the same
  refusal on every encoder, alone or repeated as job metadata (`encode_carrier_context`).
  PNG has no best-effort exception for the legacy setter (zenjpeg keeps one for job
  metadata); no established PNG test forbids ICC beside a profile zenpixels cannot identify.
- The animation encoder took a first-frame colour context that contradicted the job colour
  (a Rec. 2020 iCCP over Display P3 frames, or the context profile beside the job's sRGB
  cICP), which the still encoders refuse. It now refuses too, before the frame changes
  anything (`a_context_contradicting_the_job_colour_refuses_on_every_encoder`).

## Known Bugs: checked metadata retention (scoped qualification)

Checked PNG metadata admission previously used the core default refusal; native
HDR settings could override a supplied record, and the color resolver could
drop or replace required carriers. Focused metadata tests and selected native
integration targets passed; the broad library run did not complete. See
`docs/checked-metadata-admission.md` for the exact contract, conservative
refusals and qualification limits. The standalone fuzz graph is aligned with
the tested core and pixel revisions; its five targets passed locked compilation
on aarch64. This is not a fuzz execution.

## Known Bugs: APNG reference test scope and retention (2026-11-05)

`apng_corpus_frame_comparison` compares image-png raw subframes against native
composited frames. It reports mismatches rather than asserting compositing parity;
its existing `tested >= 10` assertion is unchanged. Both the prior dependency cohort
(core `61fb96f1`, pixels `f23ac753`) and the updated cohort (core `1816b4d0`,
pixels `fa836abf`) reported 26 matches, 72 mismatches, three native decode errors
and zero reference errors. This establishes the same observed outcomes, not APNG
compositing correctness. A test-only visitor now releases each reference frame
after comparison instead of retaining a second full animation.

The static corpus oracle exceeded a 4 GiB cgroup cap. Its isolated 6 GiB run
completed: 18,485 matches, 15 existing exclusions, two both-error inputs, zero
failures; image-png's separate fixture directory was absent. Wrapper receipt:
`rc=0 680s | peak-RSS 5.17GiB | min-avail 2677MiB | peak-load 5.98`.
The APNG roundtrip also releases duplicate native input storage before encoding,
retaining exact RGBA8 expectations and every existing pixel comparison. It passes
under an 8 GiB cap: `rc=0 120s | peak-RSS 6.27GiB | min-avail 2294MiB | peak-load 2.87`.
`sibling-cohort-check` runs both corpus tests and the disjoint remaining suite; the
remaining-suite recipe alone is not the complete gate. Full logs are referenced
from `benchmarks/sibling_cohort_2026-11-05.pointer.md`.

## Known Bugs — current pixel ICC helper visibility (2026-11-10)

Current zenpixels exposes ICC classification and synthesis through associated
methods. Three runtime calls and one test still used private free helpers.
They now use the public facades, with current core/pixel pins in root and fuzz
graphs. Existing ICC/codec assertions and profile semantics are preserved.

## Known Bugs — zenpixels 0.5 handoff

The legacy Verbatim setter let a Display P3 ICC relabel active BT.2020 still
samples. The current color check now applies to that route and rejects the
mismatch before writing a header. The matching P3 case retains the exact
profile and samples. PNG's checked cICP route retains the original code when
zenpixels maps multiple wire values to one transfer. Native builders continue
to accept legacy matrix input and write identity matrix on the wire.

Bounded push sinks receive increasing final strips with HDR and color origin.
Both PQ companion configurations use the same ICC database. Regression tests
check the ICC primaries and sampled PQ curve, and an asymmetric RGB16 fixture
checks the exact pixels and HDR metadata through a baked EXIF rotation.
