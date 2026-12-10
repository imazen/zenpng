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
#[inline]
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
#[inline]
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

/// Inverse filter for row 0 (where the implicit previous row is all zeros).
///
/// Avoids allocating a zeroed predecessor buffer and exploits exact identities
/// when `prev == 0`:
/// - `Up` (`2`) equals `None` (`0`) (`src + 0 == src`)
/// - `Paeth` (`4`) equals `Sub` (`1`): for `b = 0, c = 0`, `p = a`, so
///   `pa = 0 <= pb = a` and `pa <= pc = a` holds for every `a: u8`.
/// - `Average` (`3`) reduces to `src[i] + (dst[i - bpp] >> 1)`.
#[inline]
pub(crate) fn unfilter_first_row_from(
    filter_type: u8,
    src: &[u8],
    dst: &mut [u8],
    bpp: usize,
) -> crate::error::Result<()> {
    match filter_type {
        0 | 2 => {
            dst.copy_from_slice(src);
            Ok(())
        }
        1 | 4 => {
            sub::unfilter_sub_from(src, dst, bpp);
            Ok(())
        }
        3 => {
            let n = dst.len();
            let b = bpp.min(n);
            dst[..b].copy_from_slice(&src[..b]);
            for i in b..n {
                dst[i] = src[i].wrapping_add(dst[i - bpp] >> 1);
            }
            Ok(())
        }
        _ => Err(at!(PngError::Decode(alloc::format!(
            "unknown filter type {}",
            filter_type
        )))),
    }
}

/// In-place inverse filter for row 0 (where the implicit previous row is all zeros).
#[inline]
#[allow(dead_code)]
pub(crate) fn unfilter_first_row(
    filter_type: u8,
    row: &mut [u8],
    bpp: usize,
) -> crate::error::Result<()> {
    match filter_type {
        0 | 2 => Ok(()),
        1 | 4 => {
            sub::unfilter_sub(row, bpp);
            Ok(())
        }
        3 => {
            let n = row.len();
            for i in bpp.min(n)..n {
                row[i] = row[i].wrapping_add(row[i - bpp] >> 1);
            }
            Ok(())
        }
        _ => Err(at!(PngError::Decode(alloc::format!(
            "unknown filter type {}",
            filter_type
        )))),
    }
}

#[cfg(test)]
mod first_row_tests {
    use super::*;

    #[test]
    fn first_row_unfilter_matches_zero_prev_exhaustively() {
        for bpp in [1usize, 2, 3, 4, 6, 8] {
            for width_px in [1usize, 2, 3, 7, 16, 33, 64, 131] {
                let len = width_px * bpp;
                let zeros = alloc::vec![0u8; len];
                let src: alloc::vec::Vec<u8> = (0..len)
                    .map(|i| ((i.wrapping_mul(73) ^ (i >> 2)) & 0xff) as u8)
                    .collect();
                for filter in 0..=5u8 {
                    let mut ref_out = alloc::vec![0u8; len];
                    let mut fast_out = alloc::vec![0u8; len];
                    let mut inplace = src.clone();
                    let r_ref = unfilter_row_from(filter, &src, &mut ref_out, &zeros, bpp);
                    let r_fast = unfilter_first_row_from(filter, &src, &mut fast_out, bpp);
                    let r_in = unfilter_first_row(filter, &mut inplace, bpp);
                    assert_eq!(r_ref.is_ok(), r_fast.is_ok(), "filter={filter} bpp={bpp}");
                    assert_eq!(r_ref.is_ok(), r_in.is_ok(), "filter={filter} bpp={bpp}");
                    if r_ref.is_ok() {
                        assert_eq!(
                            fast_out, ref_out,
                            "out-of-place mismatch filter={filter} bpp={bpp} len={len}"
                        );
                        assert_eq!(
                            inplace, ref_out,
                            "in-place mismatch filter={filter} bpp={bpp} len={len}"
                        );
                    }
                }
            }
        }
    }
}
