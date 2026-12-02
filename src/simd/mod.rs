//! SIMD-accelerated PNG unfiltering.
//!
//! Dispatches to AVX2/SSE2/NEON implementations via `archmage::incant!`,
//! with scalar fallback for all filter types and bpp values.

mod avg;
mod fixed;
mod paeth;
pub(crate) mod scan;
mod sub;
mod up;

use crate::error::PngError;
#[allow(unused_imports)]
use whereat::at;

/// Expose the raw unfilter dispatch for benchmarking.
#[cfg(feature = "_dev")]
pub fn bench_unfilter_row(filter_type: u8, row: &mut [u8], prev: &[u8], bpp: usize) {
    match filter_type {
        1 => sub::unfilter_sub(row, bpp),
        2 => up::unfilter_up(row, prev),
        3 => avg::unfilter_avg(row, prev, bpp),
        4 => paeth::unfilter_paeth(row, prev, bpp),
        _ => {}
    }
}

/// SIMD-accelerated inverse filter (in-place).
pub(crate) fn unfilter_row(
    filter_type: u8,
    row: &mut [u8],
    prev: &[u8],
    bpp: usize,
) -> crate::error::Result<()> {
    match filter_type {
        0 => Ok(()),
        1 => {
            sub::unfilter_sub(row, bpp);
            Ok(())
        }
        2 => {
            up::unfilter_up(row, prev);
            Ok(())
        }
        3 => {
            avg::unfilter_avg(row, prev, bpp);
            Ok(())
        }
        4 => {
            paeth::unfilter_paeth(row, prev, bpp);
            Ok(())
        }
        _ => Err(at!(PngError::Decode(alloc::format!(
            "unknown filter type {}",
            filter_type
        )))),
    }
}

/// Fused out-of-place SIMD-accelerated inverse filter: reads filtered bytes from
/// `src` and writes reconstructed bytes directly to `dst` without an intermediate
/// row copy. `src`, `dst`, and `prev` must have equal length (`raw_row_bytes`).
pub(crate) fn unfilter_row_from(
    filter_type: u8,
    src: &[u8],
    dst: &mut [u8],
    prev: &[u8],
    bpp: usize,
) -> crate::error::Result<()> {
    match filter_type {
        0 => {
            dst.copy_from_slice(src);
            Ok(())
        }
        1 => {
            sub::unfilter_sub_from(src, dst, bpp);
            Ok(())
        }
        2 => {
            up::unfilter_up_from(src, dst, prev);
            Ok(())
        }
        3 => {
            avg::unfilter_avg_from(src, dst, prev, bpp);
            Ok(())
        }
        4 => {
            paeth::unfilter_paeth_from(src, dst, prev, bpp);
            Ok(())
        }
        _ => Err(at!(PngError::Decode(alloc::format!(
            "unknown filter type {}",
            filter_type
        )))),
    }
}
