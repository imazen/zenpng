//! Two-thread decode for ordinary (non-`iDOT`) PNGs: one thread inflates
//! filtered rows while the caller's thread unfilters and expands the rows
//! before them.
//!
//! A zlib stream decodes serially, but on large images unfiltering is about
//! as expensive as inflating (39-47% of decode instructions on RGB8 photos,
//! callgrind 2026-10-06), so overlapping the two stages saves time whenever a
//! second core is free. Output is identical to the serial decoder: rows are
//! unfiltered in order by one thread, and the producer drains the zlib stream
//! (verifying Adler-32 in strict mode) exactly as the serial path does.

#[cfg(not(target_arch = "wasm32"))]
use alloc::vec::Vec;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::mpsc;

#[cfg(not(target_arch = "wasm32"))]
use how_far::{Paced, Pulse};
#[cfg(not(target_arch = "wasm32"))]
use whereat::at;

#[cfg(not(target_arch = "wasm32"))]
use super::row::RowDecoder;
#[cfg(not(target_arch = "wasm32"))]
use crate::error::{PngError, Result};

/// Smallest filtered stream (bytes) for which two threads typically give
/// at least 1.3x the single-thread throughput (median decode time <= 0.77x),
/// per output layout. Measured 2026-10-08 on i265 P-cores (x86_64) and
/// Neoverse-N1 (arm-big, used for every other target), 3-20 imazen-26
/// renditions per format and size from 512 to 4096 px
/// (`benchmarks/decode_pipeline_crossover_2026-10-08.{md,tsv}`). Each value is the
/// smallest measured size from which every larger size passes.
#[cfg(not(target_arch = "wasm32"))]
fn pipeline_min_bytes_for(color_type: u8, bit_depth: u8) -> usize {
    const KIB: usize = 1 << 10;
    const MIB: usize = 1 << 20;
    #[cfg(target_arch = "x86_64")]
    let t = match (color_type, bit_depth) {
        (0, 8) => 1728 * KIB,   // gray8 1536 px 0.728x; 1024 px 0.832x
        (2, 8) => 2304 * KIB,   // RGB8 1024 px 0.690x; 768 px 0.862x
        (6, 8) => 3 * MIB,      // RGBA8 1024 px 0.713x; 768 px 0.775x
        (2, 16) => 10368 * KIB, // RGB16 1536 px 0.733x; 1024 px 0.791x
        // Gray+alpha, gray16, RGBA16: not measured; the largest of the above.
        _ => 10368 * KIB,
    };
    #[cfg(not(target_arch = "x86_64"))]
    let t = match (color_type, bit_depth) {
        (0, 8) => 12 * MIB,     // gray8 4096 px 0.746x; 3072 px 0.795x
        (2, 8) => 14400 * KIB,  // RGB8 2560 px 0.708x; 2048 px 0.779x
        (6, 8) => 6912 * KIB,   // RGBA8 1536 px 0.727x; 1024 px 0.879x
        (2, 16) => 28800 * KIB, // RGB16 2560 px 0.661x; 2048 px 0.772x
        _ => 28800 * KIB,
    };
    t
}

/// Filtered bytes per chunk handed between the threads.
#[cfg(not(target_arch = "wasm32"))]
const CHUNK_BYTES: usize = 128 * 1024;

/// Chunks in flight; the producer gets at most this far ahead.
#[cfg(not(target_arch = "wasm32"))]
const CHUNKS: usize = 4;

/// Test override of [`pipeline_min_bytes_for`] (0 = none), so small test
/// images exercise the pipeline. `_dev` only.
#[cfg(feature = "_dev")]
pub(crate) static MIN_BYTES_OVERRIDE: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

#[cfg(feature = "_dev")]
std::thread_local! {
    /// Pipelined decodes started on this thread, for tests that must prove
    /// the path ran (per thread, so concurrent tests don't count).
    pub(crate) static RUNS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

#[cfg(all(feature = "_dev", not(target_arch = "wasm32")))]
fn count_run() {
    RUNS.with(|r| r.set(r.get() + 1));
}
#[cfg(all(not(feature = "_dev"), not(target_arch = "wasm32")))]
fn count_run() {}

/// [`pipeline_min_bytes_for`] (or [`MIN_BYTES_OVERRIDE`]), or with the `_dev` feature the
/// `ZENPNG_PIPELINE_MIN_BYTES` override (threshold sweeps).
#[cfg(not(target_arch = "wasm32"))]
fn pipeline_min_bytes(color_type: u8, bit_depth: u8) -> usize {
    #[cfg(feature = "_dev")]
    {
        let v = MIN_BYTES_OVERRIDE.load(core::sync::atomic::Ordering::Relaxed);
        if v != 0 {
            return v;
        }
    }
    #[cfg(feature = "_dev")]
    if let Some(v) = std::env::var("ZENPNG_PIPELINE_MIN_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return v;
    }
    pipeline_min_bytes_for(color_type, bit_depth)
}

/// Whether decoding `ihdr`'s image with `max_threads` should pipeline.
///
/// Palette and sub-byte gray images don't: their rows expand to 3-8 output
/// bytes per filtered byte on the consumer thread, so it is the bottleneck
/// and the handoff only adds cost (pal8 at 1024 px ran 1.32x slower
/// pipelined on i265 P-cores, `benchmarks/pareto_x86_decode_2026-10-07.md`;
/// RGB8 0.83x, RGBA8 0.78x, RGB16 0.92x, gray8 0.99x). Other layouts
/// pipeline from [`pipeline_min_bytes_for`] filtered bytes, where two threads
/// typically reach 1.3x the one-thread throughput.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn worth_it(ihdr: &crate::chunk::ihdr::Ihdr, max_threads: usize) -> bool {
    let Ok(raw) = ihdr.raw_row_bytes() else {
        return false;
    };
    let filtered_bytes = (ihdr.height as usize).saturating_mul(raw + 1);
    max_threads != 1
        && ihdr.color_type != 3
        && ihdr.bit_depth >= 8
        && filtered_bytes >= pipeline_min_bytes(ihdr.color_type, ihdr.bit_depth)
        && std::thread::available_parallelism().is_ok_and(|n| n.get() >= 2)
}

/// wasm32 has no usable `std::thread`, so pipelining never engages; the
/// compile-time false also lets LLVM drop `run`/`Piped` and their thread
/// code from wasm builds entirely.
#[cfg(target_arch = "wasm32")]
pub(crate) fn worth_it(_ihdr: &crate::chunk::ihdr::Ihdr, _max_threads: usize) -> bool {
    false
}

/// Inflate all `rows` filtered rows of `reader` on a second thread and call
/// `consume(y, filtered_row)` for each, in order, on this thread. Drains the
/// zlib stream after the last row (`RowDecoder::finish_stream`). Returns the
/// reader for metadata collection.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn run<'a>(
    reader: RowDecoder<'a>,
    rows: usize,
    pulse: &dyn Pulse,
    mut consume: impl FnMut(usize, &[u8]) -> Result<()>,
) -> Result<RowDecoder<'a>> {
    run_chunks(reader, rows, pulse, |y, stride, chunk| {
        for (r, row) in chunk.chunks_exact(stride).enumerate() {
            consume(y + r, row)?;
        }
        Ok(())
    })
}

/// Like `run`, lending a batch of filtered rows on the caller's thread.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn run_chunks<'a>(
    mut reader: RowDecoder<'a>,
    rows: usize,
    pulse: &dyn Pulse,
    mut consume: impl FnMut(usize, usize, &[u8]) -> Result<()>,
) -> Result<RowDecoder<'a>> {
    count_run();
    let stride = reader.stride();
    let per_chunk = (CHUNK_BYTES / stride).max(1);
    let (full_tx, full_rx) = mpsc::sync_channel::<Result<(Vec<u8>, usize)>>(CHUNKS);
    let (empty_tx, empty_rx) = mpsc::channel::<Vec<u8>>();
    for _ in 0..CHUNKS {
        // Small and bounded by the row width, not by untrusted totals.
        empty_tx
            .send(alloc::vec![0u8; per_chunk * stride])
            .expect("receiver alive");
    }

    // Producer thread checks cancellation only (consumer thread reports row
    // progress on `pulse` so units are counted once, without cross-thread skew).
    let producer_stop = how_far::StopOnly::borrowed(pulse);

    std::thread::scope(|s| {
        let producer = s.spawn(move || -> (RowDecoder<'a>, bool) {
            let mut y = 0;
            while y < rows {
                let Ok(mut buf) = empty_rx.recv() else {
                    return (reader, false); // consumer stopped
                };
                let n = per_chunk.min(rows - y);
                let mut res = Ok(());
                for r in 0..n {
                    match reader
                        .next_filtered_row(&mut buf[r * stride..(r + 1) * stride], &producer_stop)
                    {
                        Some(Ok(())) => {}
                        Some(Err(e)) => {
                            res = Err(e);
                            break;
                        }
                        None => {
                            res = Err(at!(PngError::Truncated(alloc::format!(
                                "image data ends at row {}",
                                y + r
                            ))));
                            break;
                        }
                    }
                }
                let failed = res.is_err();
                if full_tx.send(res.map(|()| (buf, n))).is_err() || failed {
                    return (reader, false);
                }
                y += n;
            }
            let drained = reader.finish_stream_with_pulse(&producer_stop);
            let ok = drained.is_ok();
            if let Err(e) = drained {
                let _ = full_tx.send(Err(e));
            }
            (reader, ok)
        });

        let mut y = 0;
        let mut outcome = Ok(());
        let observe = pulse.may_report() || pulse.may_stop();
        let mut paced = Paced::new(pulse, 1);
        while y < rows {
            let (buf, n) = match full_rx.recv() {
                Ok(Ok(chunk)) => chunk,
                Ok(Err(e)) => {
                    outcome = Err(e);
                    break;
                }
                Err(_) => {
                    outcome = Err(at!(PngError::Internal(
                        zencodec::errors::InternalKind::Bug,
                        "decode pipeline producer stopped early".into()
                    )));
                    break;
                }
            };
            // Cancellation is checked here, on the caller's thread; the
            // producer stops when this side hangs up.
            if observe && let Err(e) = pulse.check() {
                outcome = Err(at!(PngError::from(e)));
                break;
            }
            if let Err(e) = consume(y, stride, &buf[..n * stride]) {
                outcome = Err(e);
                break;
            }
            if observe && let Err(e) = paced.step(n as u64) {
                outcome = Err(at!(PngError::from(e)));
                break;
            }
            y += n;
            let _ = empty_tx.send(buf);
        }
        if observe
            && outcome.is_ok()
            && let Err(e) = paced.finish()
        {
            outcome = Err(at!(PngError::from(e)));
        }
        // Stop the producer if we bailed, then collect it.
        drop(empty_tx);
        let (reader, drained) = producer
            .join()
            .unwrap_or_else(|e| std::panic::resume_unwind(e));
        outcome?;
        if !drained {
            // The drain error was sent after the last chunk.
            if let Ok(Err(e)) = full_rx.recv() {
                return Err(e);
            }
        }
        Ok(reader)
    })
}

/// Unfilter `filtered` (filter byte + row) into row `y` of `out`, whose rows
/// are `row_bytes` long; the filter's predecessor is row `y - 1` of `out`, or
/// an implicit all-zero row for `y == 0`.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn unfilter_into(
    out: &mut [u8],
    y: usize,
    row_bytes: usize,
    filtered: &[u8],
    bpp: usize,
) -> Result<()> {
    unfilter_into_strided(out, y, row_bytes, row_bytes, filtered, bpp)
}

/// Strided variant of [`unfilter_into`]: row `y` begins at byte offset
/// `y * dst_stride` and holds `row_bytes` active bytes (`dst_stride >= row_bytes`).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn unfilter_into_strided(
    out: &mut [u8],
    y: usize,
    row_bytes: usize,
    dst_stride: usize,
    filtered: &[u8],
    bpp: usize,
) -> Result<()> {
    if y == 0 {
        return super::row::unfilter_first_row_from(
            filtered[0],
            &filtered[1..1 + row_bytes],
            &mut out[..row_bytes],
            bpp,
        );
    }
    let (done, rest) = out.split_at_mut(y * dst_stride);
    let row = &mut rest[..row_bytes];
    let prev_off = (y - 1) * dst_stride;
    let prev = &done[prev_off..prev_off + row_bytes];
    super::row::unfilter_row_from(filtered[0], &filtered[1..1 + row_bytes], row, prev, bpp)
}

/// [`run`]'s producer on an owned reader, for pull-style consumers (the
/// zencodec streaming decoder): a second thread inflates filtered rows while
/// the caller takes them one at a time with [`Piped::next_row`].
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct Piped {
    full_rx: mpsc::Receiver<Result<(Vec<u8>, usize)>>,
    empty_tx: Option<mpsc::Sender<Vec<u8>>>,
    producer: Option<std::thread::JoinHandle<bool>>,
    /// The chunk being read: buffer, rows in it, next row index.
    chunk: Option<(Vec<u8>, usize, usize)>,
    stride: usize,
}

#[cfg(not(target_arch = "wasm32"))]
impl Piped {
    /// Start inflating `rows` rows of `reader` on a new thread.
    pub(crate) fn spawn(mut reader: RowDecoder<'static>, rows: usize) -> Self {
        count_run();
        let stride = reader.stride();
        let per_chunk = (CHUNK_BYTES / stride).max(1);
        let (full_tx, full_rx) = mpsc::sync_channel::<Result<(Vec<u8>, usize)>>(CHUNKS);
        let (empty_tx, empty_rx) = mpsc::channel::<Vec<u8>>();
        for _ in 0..CHUNKS {
            empty_tx
                .send(alloc::vec![0u8; per_chunk * stride])
                .expect("receiver alive");
        }
        let producer = std::thread::spawn(move || -> bool {
            let mut y = 0;
            while y < rows {
                let Ok(mut buf) = empty_rx.recv() else {
                    return false; // consumer gone
                };
                let n = per_chunk.min(rows - y);
                let mut res = Ok(());
                for r in 0..n {
                    match reader.next_filtered_row(
                        &mut buf[r * stride..(r + 1) * stride],
                        &how_far::NoPulse,
                    ) {
                        Some(Ok(())) => {}
                        Some(Err(e)) => {
                            res = Err(e);
                            break;
                        }
                        None => {
                            res = Err(at!(PngError::Truncated(alloc::format!(
                                "image data ends at row {}",
                                y + r
                            ))));
                            break;
                        }
                    }
                }
                let failed = res.is_err();
                if full_tx.send(res.map(|()| (buf, n))).is_err() || failed {
                    return false;
                }
                y += n;
            }
            match reader.finish_stream() {
                Ok(()) => true,
                Err(e) => {
                    let _ = full_tx.send(Err(e));
                    false
                }
            }
        });
        Self {
            full_rx,
            empty_tx: Some(empty_tx),
            producer: Some(producer),
            chunk: None,
            stride,
        }
    }

    /// The next filtered row (filter byte + row data), in order.
    pub(crate) fn next_row(&mut self) -> Result<&[u8]> {
        if let Some((buf, n, next)) = self.chunk.take() {
            if next < n {
                self.chunk = Some((buf, n, next));
            } else if let Some(tx) = &self.empty_tx {
                let _ = tx.send(buf);
            }
        }
        if self.chunk.is_none() {
            let (buf, n) = match self.full_rx.recv() {
                Ok(Ok(chunk)) => chunk,
                Ok(Err(e)) => return Err(e),
                Err(_) => {
                    return Err(at!(PngError::Internal(
                        zencodec::errors::InternalKind::Bug,
                        "decode pipeline producer stopped early".into()
                    )));
                }
            };
            self.chunk = Some((buf, n, 0));
        }
        let (buf, _, next) = self.chunk.as_mut().expect("chunk set above");
        let r = *next;
        *next += 1;
        Ok(&buf[r * self.stride..(r + 1) * self.stride])
    }

    /// After the last row: wait for the producer's drain of the zlib stream
    /// (it verifies Adler-32 in strict mode) and report its error, if any.
    pub(crate) fn finish(&mut self) -> Result<()> {
        self.empty_tx = None;
        let Some(producer) = self.producer.take() else {
            return Ok(());
        };
        let drained = producer
            .join()
            .unwrap_or_else(|e| std::panic::resume_unwind(e));
        if !drained && let Ok(Err(e)) = self.full_rx.recv() {
            return Err(e);
        }
        Ok(())
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for Piped {
    fn drop(&mut self) {
        // Hanging up both channels stops the producer wherever it waits; a
        // dropped decoder doesn't wait for it.
        self.empty_tx = None;
    }
}
