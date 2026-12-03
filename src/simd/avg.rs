//! Average filter: `row[i] += floor((left + above) / 2)`
//!
//! Uses the exact 8-bit `pavgb` identity on x86_64:
//! `floor((a + b) / 2) = avg_epu8(a, b) - ((a ^ b) & 1)`
//! giving a 3-cycle critical path per pixel in `u8` lanes with zero widening/narrowing,
//! across `bpp = 1, 3, 4` (both in-place and fused out-of-place `*_from`).

use archmage::prelude::*;
#[cfg(target_arch = "x86_64")]
use safe_unaligned_simd::x86_64::{_mm_loadu_si128, _mm_storeu_si32, _mm_storeu_si128};

pub(crate) fn unfilter_avg(row: &mut [u8], prev: &[u8], bpp: usize) {
    #[cfg(target_arch = "aarch64")]
    if row.len() <= bpp {
        return unfilter_avg_scalar_any(row, prev, bpp);
    }
    match bpp {
        1 => incant!(unfilter_avg_bpp1_impl(row, prev), [v3, v2, scalar]),
        3 => incant!(unfilter_avg_bpp3_impl(row, prev), [v3, v2, scalar]),
        4 => incant!(
            unfilter_avg_bpp4_impl(row, prev),
            [v3, v2, v1, neon, scalar]
        ),
        _ => unfilter_avg_scalar_any(row, prev, bpp),
    }
}

/// Fused out-of-place Average unfilter:
/// `dst[i] = src[i] + floor((dst[i - bpp] + prev[i]) / 2)`.
pub(crate) fn unfilter_avg_from(src: &[u8], dst: &mut [u8], prev: &[u8], bpp: usize) {
    let len = dst.len().min(src.len()).min(prev.len());
    let src = &src[..len];
    let dst = &mut dst[..len];
    let prev = &prev[..len];
    match bpp {
        1 => incant!(
            unfilter_avg_from_bpp1_impl(src, dst, prev),
            [v3, v2, scalar]
        ),
        3 => incant!(
            unfilter_avg_from_bpp3_impl(src, dst, prev),
            [v3, v2, scalar]
        ),
        4 => incant!(
            unfilter_avg_from_bpp4_impl(src, dst, prev),
            [v3, v2, v1, neon, scalar]
        ),
        _ => unfilter_avg_from_scalar_any(src, dst, prev, bpp),
    }
}

// ── Scalar implementations ───────────────────────────────────────────

fn unfilter_avg_scalar_any(row: &mut [u8], prev: &[u8], bpp: usize) {
    let len = row.len();
    if prev.len() == len && super::fixed::by_bpp!(bpp, len, avg(row, prev)).is_some() {
        return;
    }
    for i in 0..bpp.min(len) {
        row[i] = row[i].wrapping_add(prev[i] >> 1);
    }
    for i in bpp..len {
        let avg = ((row[i - bpp] as u16 + prev[i] as u16) >> 1) as u8;
        row[i] = row[i].wrapping_add(avg);
    }
}

fn unfilter_avg_from_scalar_any(src: &[u8], dst: &mut [u8], prev: &[u8], bpp: usize) {
    let len = dst.len().min(src.len()).min(prev.len());
    if super::fixed::by_bpp!(
        bpp,
        len,
        avg_from(&src[..len], &mut dst[..len], &prev[..len])
    )
    .is_some()
    {
        return;
    }
    let first = bpp.min(len);
    for i in 0..first {
        dst[i] = src[i].wrapping_add(prev[i] >> 1);
    }
    for i in first..len {
        let avg = ((dst[i - bpp] as u16 + prev[i] as u16) >> 1) as u8;
        dst[i] = src[i].wrapping_add(avg);
    }
}

// ── x86_64 3-cycle u8 pavgb helpers (SSE2 / SSSE3 / AVX2) ────────────

/// One pixel step: `next_a = (f + avg_epu8(a, b)) - ((a ^ b) & 1)` (wrapping u8).
/// Critical path from `a` to `next_a`: 3 cycles (`pavgb`/`pxor` -> `paddb`/`pand` -> `psubb`).
#[cfg(target_arch = "x86_64")]
#[inline(always)]
#[rite]
fn avg_step_u8(_token: X64V1Token, a: __m128i, b: __m128i, f: __m128i, one: __m128i) -> __m128i {
    let avg_hi = _mm_avg_epu8(a, b);
    let xor = _mm_xor_si128(a, b);
    let f_hi = _mm_add_epi8(f, avg_hi);
    let odd = _mm_and_si128(xor, one);
    _mm_sub_epi8(f_hi, odd)
}

#[cfg(target_arch = "x86_64")]
#[rite]
fn store12_sse2(_token: X64V1Token, dst: &mut [u8], v: __m128i) {
    let lo = (_mm_cvtsi128_si64(v) as u64).to_le_bytes();
    dst[..8].copy_from_slice(&lo);
    _mm_storeu_si32(
        <&mut [u8; 4]>::try_from(&mut dst[8..12]).unwrap(),
        _mm_srli_si128::<8>(v),
    );
}

// ── x86_64 bpp=3 (V3 / V2) ───────────────────────────────────────────

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_avg_bpp3_impl_v3(token: Desktop64, row: &mut [u8], prev: &[u8]) {
    unfilter_avg_bpp3_body(token.v2(), row, prev);
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_avg_bpp3_impl_v2(token: X64V2Token, row: &mut [u8], prev: &[u8]) {
    unfilter_avg_bpp3_body(token, row, prev);
}

#[cfg(target_arch = "x86_64")]
#[rite]
fn unfilter_avg_bpp3_body(token: X64V2Token, row: &mut [u8], prev: &[u8]) {
    let len = row.len().min(prev.len());
    let v1 = token.v1();
    let one = _mm_set1_epi8(1);
    let mut a = _mm_setzero_si128();
    let mut i = 0;

    while i + 16 <= len {
        let b16 = _mm_loadu_si128(<&[u8; 16]>::try_from(&prev[i..i + 16]).unwrap());
        let f16 = _mm_loadu_si128(<&[u8; 16]>::try_from(&row[i..i + 16]).unwrap());

        a = avg_step_u8(v1, a, b16, f16, one);
        let mut acc = _mm_alignr_epi8::<3>(a, a);
        a = avg_step_u8(
            v1,
            a,
            _mm_srli_si128::<3>(b16),
            _mm_srli_si128::<3>(f16),
            one,
        );
        acc = _mm_alignr_epi8::<3>(a, acc);
        a = avg_step_u8(
            v1,
            a,
            _mm_srli_si128::<6>(b16),
            _mm_srli_si128::<6>(f16),
            one,
        );
        acc = _mm_alignr_epi8::<3>(a, acc);
        a = avg_step_u8(
            v1,
            a,
            _mm_srli_si128::<9>(b16),
            _mm_srli_si128::<9>(f16),
            one,
        );
        acc = _mm_alignr_epi8::<3>(a, acc);

        let out12 = _mm_srli_si128::<4>(acc);
        store12_sse2(v1, &mut row[i..i + 12], out12);
        i += 12;
    }

    if i == 0 {
        let first = 3.min(len);
        for j in 0..first {
            row[j] = row[j].wrapping_add(prev[j] >> 1);
        }
        i = first;
    }
    for j in i..len {
        let avg = ((row[j - 3] as u16 + prev[j] as u16) >> 1) as u8;
        row[j] = row[j].wrapping_add(avg);
    }
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_avg_from_bpp3_impl_v3(token: Desktop64, src: &[u8], dst: &mut [u8], prev: &[u8]) {
    unfilter_avg_from_bpp3_body(token.v2(), src, dst, prev);
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_avg_from_bpp3_impl_v2(token: X64V2Token, src: &[u8], dst: &mut [u8], prev: &[u8]) {
    unfilter_avg_from_bpp3_body(token, src, dst, prev);
}

#[cfg(target_arch = "x86_64")]
#[rite]
fn unfilter_avg_from_bpp3_body(token: X64V2Token, src: &[u8], dst: &mut [u8], prev: &[u8]) {
    let len = dst.len().min(src.len()).min(prev.len());
    let v1 = token.v1();
    let one = _mm_set1_epi8(1);
    let mut a = _mm_setzero_si128();
    let mut i = 0;

    while i + 16 <= len {
        let b16 = _mm_loadu_si128(<&[u8; 16]>::try_from(&prev[i..i + 16]).unwrap());
        let f16 = _mm_loadu_si128(<&[u8; 16]>::try_from(&src[i..i + 16]).unwrap());

        a = avg_step_u8(v1, a, b16, f16, one);
        let mut acc = _mm_alignr_epi8::<3>(a, a);
        a = avg_step_u8(
            v1,
            a,
            _mm_srli_si128::<3>(b16),
            _mm_srli_si128::<3>(f16),
            one,
        );
        acc = _mm_alignr_epi8::<3>(a, acc);
        a = avg_step_u8(
            v1,
            a,
            _mm_srli_si128::<6>(b16),
            _mm_srli_si128::<6>(f16),
            one,
        );
        acc = _mm_alignr_epi8::<3>(a, acc);
        a = avg_step_u8(
            v1,
            a,
            _mm_srli_si128::<9>(b16),
            _mm_srli_si128::<9>(f16),
            one,
        );
        acc = _mm_alignr_epi8::<3>(a, acc);
        a = avg_step_u8(
            v1,
            a,
            _mm_srli_si128::<12>(b16),
            _mm_srli_si128::<12>(f16),
            one,
        );
        acc = _mm_alignr_epi8::<3>(a, acc);

        let out15 = _mm_srli_si128::<1>(acc);
        _mm_storeu_si128(
            <&mut [u8; 16]>::try_from(&mut dst[i..i + 16]).unwrap(),
            out15,
        );
        i += 15;
    }

    if i == 0 {
        let first = 3.min(len);
        for j in 0..first {
            dst[j] = src[j].wrapping_add(prev[j] >> 1);
        }
        i = first;
    }
    for j in i..len {
        let avg = ((dst[j - 3] as u16 + prev[j] as u16) >> 1) as u8;
        dst[j] = src[j].wrapping_add(avg);
    }
}

// ── x86_64 bpp=4 (V3 / V2 / V1) ──────────────────────────────────────

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_avg_bpp4_impl_v3(token: Desktop64, row: &mut [u8], prev: &[u8]) {
    unfilter_avg_bpp4_body_v2(token.v2(), row, prev);
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_avg_bpp4_impl_v2(token: X64V2Token, row: &mut [u8], prev: &[u8]) {
    unfilter_avg_bpp4_body_v2(token, row, prev);
}

#[cfg(target_arch = "x86_64")]
#[rite]
fn unfilter_avg_bpp4_body_v2(token: X64V2Token, row: &mut [u8], prev: &[u8]) {
    let len = row.len().min(prev.len());
    let v1 = token.v1();
    let one = _mm_set1_epi8(1);
    let mut a = _mm_setzero_si128();
    let mut i = 0;

    while i + 16 <= len {
        let b16 = _mm_loadu_si128(<&[u8; 16]>::try_from(&prev[i..i + 16]).unwrap());
        let f16 = _mm_loadu_si128(<&[u8; 16]>::try_from(&row[i..i + 16]).unwrap());

        a = avg_step_u8(v1, a, b16, f16, one);
        let mut acc = _mm_alignr_epi8::<4>(a, a);
        a = avg_step_u8(
            v1,
            a,
            _mm_srli_si128::<4>(b16),
            _mm_srli_si128::<4>(f16),
            one,
        );
        acc = _mm_alignr_epi8::<4>(a, acc);
        a = avg_step_u8(
            v1,
            a,
            _mm_srli_si128::<8>(b16),
            _mm_srli_si128::<8>(f16),
            one,
        );
        acc = _mm_alignr_epi8::<4>(a, acc);
        a = avg_step_u8(
            v1,
            a,
            _mm_srli_si128::<12>(b16),
            _mm_srli_si128::<12>(f16),
            one,
        );
        acc = _mm_alignr_epi8::<4>(a, acc);

        _mm_storeu_si128(<&mut [u8; 16]>::try_from(&mut row[i..i + 16]).unwrap(), acc);
        i += 16;
    }

    if i == 0 {
        let first = 4.min(len);
        for j in 0..first {
            row[j] = row[j].wrapping_add(prev[j] >> 1);
        }
        i = first;
    }
    for j in i..len {
        let avg = ((row[j - 4] as u16 + prev[j] as u16) >> 1) as u8;
        row[j] = row[j].wrapping_add(avg);
    }
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_avg_bpp4_impl_v1(token: X64V1Token, row: &mut [u8], prev: &[u8]) {
    let len = row.len().min(prev.len());
    if len < 4 {
        unfilter_avg_scalar_any(row, prev, 4);
        return;
    }
    let one = _mm_set1_epi8(1);
    let mut a = _mm_setzero_si128();
    let mut i = 0;
    while i + 4 <= len {
        let b = safe_unaligned_simd::x86_64::_mm_loadu_si32(
            <&[u8; 4]>::try_from(&prev[i..i + 4]).unwrap(),
        );
        let f = safe_unaligned_simd::x86_64::_mm_loadu_si32(
            <&[u8; 4]>::try_from(&row[i..i + 4]).unwrap(),
        );
        a = avg_step_u8(token, a, b, f, one);
        _mm_storeu_si32(<&mut [u8; 4]>::try_from(&mut row[i..i + 4]).unwrap(), a);
        i += 4;
    }
    for j in i..len {
        let avg = ((row[j - 4] as u16 + prev[j] as u16) >> 1) as u8;
        row[j] = row[j].wrapping_add(avg);
    }
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_avg_from_bpp4_impl_v3(token: Desktop64, src: &[u8], dst: &mut [u8], prev: &[u8]) {
    unfilter_avg_from_bpp4_body_v2(token.v2(), src, dst, prev);
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_avg_from_bpp4_impl_v2(token: X64V2Token, src: &[u8], dst: &mut [u8], prev: &[u8]) {
    unfilter_avg_from_bpp4_body_v2(token, src, dst, prev);
}

#[cfg(target_arch = "x86_64")]
#[rite]
fn unfilter_avg_from_bpp4_body_v2(token: X64V2Token, src: &[u8], dst: &mut [u8], prev: &[u8]) {
    let len = dst.len().min(src.len()).min(prev.len());
    let v1 = token.v1();
    let one = _mm_set1_epi8(1);
    let mut a = _mm_setzero_si128();
    let mut i = 0;

    while i + 16 <= len {
        let b16 = _mm_loadu_si128(<&[u8; 16]>::try_from(&prev[i..i + 16]).unwrap());
        let f16 = _mm_loadu_si128(<&[u8; 16]>::try_from(&src[i..i + 16]).unwrap());

        a = avg_step_u8(v1, a, b16, f16, one);
        let mut acc = _mm_alignr_epi8::<4>(a, a);
        a = avg_step_u8(
            v1,
            a,
            _mm_srli_si128::<4>(b16),
            _mm_srli_si128::<4>(f16),
            one,
        );
        acc = _mm_alignr_epi8::<4>(a, acc);
        a = avg_step_u8(
            v1,
            a,
            _mm_srli_si128::<8>(b16),
            _mm_srli_si128::<8>(f16),
            one,
        );
        acc = _mm_alignr_epi8::<4>(a, acc);
        a = avg_step_u8(
            v1,
            a,
            _mm_srli_si128::<12>(b16),
            _mm_srli_si128::<12>(f16),
            one,
        );
        acc = _mm_alignr_epi8::<4>(a, acc);

        _mm_storeu_si128(<&mut [u8; 16]>::try_from(&mut dst[i..i + 16]).unwrap(), acc);
        i += 16;
    }

    if i == 0 {
        let first = 4.min(len);
        for j in 0..first {
            dst[j] = src[j].wrapping_add(prev[j] >> 1);
        }
        i = first;
    }
    for j in i..len {
        let avg = ((dst[j - 4] as u16 + prev[j] as u16) >> 1) as u8;
        dst[j] = src[j].wrapping_add(avg);
    }
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_avg_from_bpp4_impl_v1(token: X64V1Token, src: &[u8], dst: &mut [u8], prev: &[u8]) {
    let len = dst.len().min(src.len()).min(prev.len());
    if len < 4 {
        unfilter_avg_from_scalar_any(src, dst, prev, 4);
        return;
    }
    let one = _mm_set1_epi8(1);
    let mut a = _mm_setzero_si128();
    let mut i = 0;
    while i + 4 <= len {
        let b = safe_unaligned_simd::x86_64::_mm_loadu_si32(
            <&[u8; 4]>::try_from(&prev[i..i + 4]).unwrap(),
        );
        let f = safe_unaligned_simd::x86_64::_mm_loadu_si32(
            <&[u8; 4]>::try_from(&src[i..i + 4]).unwrap(),
        );
        a = avg_step_u8(token, a, b, f, one);
        _mm_storeu_si32(<&mut [u8; 4]>::try_from(&mut dst[i..i + 4]).unwrap(), a);
        i += 4;
    }
    for j in i..len {
        let avg = ((dst[j - 4] as u16 + prev[j] as u16) >> 1) as u8;
        dst[j] = src[j].wrapping_add(avg);
    }
}

// ── x86_64 bpp=1 (V3 / V2) ───────────────────────────────────────────

#[cfg(target_arch = "x86_64")]
#[rite]
fn avg_step_16_bpp1(
    token: X64V2Token,
    mut a: __m128i,
    mut b: __m128i,
    mut f: __m128i,
    one: __m128i,
) -> (__m128i, __m128i) {
    let v1 = token.v1();
    let mut acc = _mm_setzero_si128();
    for _ in 0..16 {
        a = avg_step_u8(v1, a, b, f, one);
        acc = _mm_alignr_epi8::<1>(a, acc);
        b = _mm_srli_si128::<1>(b);
        f = _mm_srli_si128::<1>(f);
    }
    (a, acc)
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_avg_bpp1_impl_v3(token: Desktop64, row: &mut [u8], prev: &[u8]) {
    unfilter_avg_bpp1_body(token.v2(), row, prev);
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_avg_bpp1_impl_v2(token: X64V2Token, row: &mut [u8], prev: &[u8]) {
    unfilter_avg_bpp1_body(token, row, prev);
}

#[cfg(target_arch = "x86_64")]
#[rite]
fn unfilter_avg_bpp1_body(token: X64V2Token, row: &mut [u8], prev: &[u8]) {
    let len = row.len().min(prev.len());
    let one = _mm_set1_epi8(1);
    let mut a = _mm_setzero_si128();
    let mut i = 0;

    while i + 16 <= len {
        let b16 = _mm_loadu_si128(<&[u8; 16]>::try_from(&prev[i..i + 16]).unwrap());
        let f16 = _mm_loadu_si128(<&[u8; 16]>::try_from(&row[i..i + 16]).unwrap());
        let (next_a, out) = avg_step_16_bpp1(token, a, b16, f16, one);
        _mm_storeu_si128(<&mut [u8; 16]>::try_from(&mut row[i..i + 16]).unwrap(), out);
        a = next_a;
        i += 16;
    }

    if i == 0 && len > 0 {
        row[0] = row[0].wrapping_add(prev[0] >> 1);
        i = 1;
    }
    for j in i..len {
        let avg = ((row[j - 1] as u16 + prev[j] as u16) >> 1) as u8;
        row[j] = row[j].wrapping_add(avg);
    }
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_avg_from_bpp1_impl_v3(token: Desktop64, src: &[u8], dst: &mut [u8], prev: &[u8]) {
    unfilter_avg_from_bpp1_body(token.v2(), src, dst, prev);
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_avg_from_bpp1_impl_v2(token: X64V2Token, src: &[u8], dst: &mut [u8], prev: &[u8]) {
    unfilter_avg_from_bpp1_body(token, src, dst, prev);
}

#[cfg(target_arch = "x86_64")]
#[rite]
fn unfilter_avg_from_bpp1_body(token: X64V2Token, src: &[u8], dst: &mut [u8], prev: &[u8]) {
    let len = dst.len().min(src.len()).min(prev.len());
    let one = _mm_set1_epi8(1);
    let mut a = _mm_setzero_si128();
    let mut i = 0;

    while i + 16 <= len {
        let b16 = _mm_loadu_si128(<&[u8; 16]>::try_from(&prev[i..i + 16]).unwrap());
        let f16 = _mm_loadu_si128(<&[u8; 16]>::try_from(&src[i..i + 16]).unwrap());
        let (next_a, out) = avg_step_16_bpp1(token, a, b16, f16, one);
        _mm_storeu_si128(<&mut [u8; 16]>::try_from(&mut dst[i..i + 16]).unwrap(), out);
        a = next_a;
        i += 16;
    }

    if i == 0 && len > 0 {
        dst[0] = src[0].wrapping_add(prev[0] >> 1);
        i = 1;
    }
    for j in i..len {
        let avg = ((dst[j - 1] as u16 + prev[j] as u16) >> 1) as u8;
        dst[j] = src[j].wrapping_add(avg);
    }
}

// ── NEON bpp=4 (aarch64) ─────────────────────────────────────────────

#[cfg(target_arch = "aarch64")]
#[arcane]
pub(crate) fn unfilter_avg_bpp4_impl_neon(_token: NeonToken, row: &mut [u8], prev: &[u8]) {
    if row.len() < 4 {
        return;
    }
    let prev = &prev[..row.len() / 4 * 4];
    let mut left = vdup_n_u8(0);
    for (pixel, above) in row
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(prev.as_chunks::<4>().0)
    {
        let b = vcreate_u8(u32::from_le_bytes(*above) as u64);
        let predictor = vhadd_u8(left, b);
        let filtered = vcreate_u8(u32::from_le_bytes(*pixel) as u64);
        left = vadd_u8(filtered, predictor);
        *pixel = vget_lane_u32::<0>(vreinterpret_u32_u8(left)).to_le_bytes();
    }
}

#[cfg(target_arch = "aarch64")]
#[arcane]
fn unfilter_avg_from_bpp4_impl_neon(_token: NeonToken, src: &[u8], dst: &mut [u8], prev: &[u8]) {
    let len = dst.len().min(src.len()).min(prev.len());
    if len < 4 {
        unfilter_avg_from_scalar_any(src, dst, prev, 4);
        return;
    }
    let mut left = vdup_n_u8(0);
    for ((pixel, &filt), above) in dst[..len]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(src[..len].as_chunks::<4>().0)
        .zip(prev[..len].as_chunks::<4>().0)
    {
        let b = vcreate_u8(u32::from_le_bytes(*above) as u64);
        let predictor = vhadd_u8(left, b);
        let filtered = vcreate_u8(u32::from_le_bytes(filt) as u64);
        left = vadd_u8(filtered, predictor);
        *pixel = vget_lane_u32::<0>(vreinterpret_u32_u8(left)).to_le_bytes();
    }
}

// Scalar fallbacks for incant! dispatch
fn unfilter_avg_bpp1_impl_scalar(_token: ScalarToken, row: &mut [u8], prev: &[u8]) {
    unfilter_avg_scalar_any(row, prev, 1);
}

fn unfilter_avg_from_bpp1_impl_scalar(
    _token: ScalarToken,
    src: &[u8],
    dst: &mut [u8],
    prev: &[u8],
) {
    unfilter_avg_from_scalar_any(src, dst, prev, 1);
}

fn unfilter_avg_bpp3_impl_scalar(_token: ScalarToken, row: &mut [u8], prev: &[u8]) {
    unfilter_avg_scalar_any(row, prev, 3);
}

fn unfilter_avg_from_bpp3_impl_scalar(
    _token: ScalarToken,
    src: &[u8],
    dst: &mut [u8],
    prev: &[u8],
) {
    unfilter_avg_from_scalar_any(src, dst, prev, 3);
}

pub(crate) fn unfilter_avg_bpp4_impl_scalar(_token: ScalarToken, row: &mut [u8], prev: &[u8]) {
    unfilter_avg_scalar_any(row, prev, 4);
}

fn unfilter_avg_from_bpp4_impl_scalar(
    _token: ScalarToken,
    src: &[u8],
    dst: &mut [u8],
    prev: &[u8],
) {
    unfilter_avg_from_scalar_any(src, dst, prev, 4);
}

#[cfg(test)]
mod tests {
    use archmage::testing::{CompileTimePolicy, for_each_token_permutation};

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn neon_halving_add_matches_all_byte_pairs() {
        use super::unfilter_avg_bpp4_impl_neon;
        use archmage::{NeonToken, SimdToken};
        let token = NeonToken::summon().expect("aarch64 NEON");
        for left in 0..=255u8 {
            for above in 0..=255u8 {
                let mut row = [left, left, left, left, 0, 1, 127, 255];
                let prev = [0, 0, 0, 0, above, above, above, above];
                let mut expected = row;
                scalar_avg(&mut expected, &prev, 4);
                unfilter_avg_bpp4_impl_neon(token, &mut row, &prev);
                assert_eq!(row, expected, "left={left} above={above}");
            }
        }
    }

    fn scalar_avg(row: &mut [u8], prev: &[u8], bpp: usize) {
        let len = row.len();
        for i in 0..bpp.min(len) {
            row[i] = row[i].wrapping_add(prev[i] >> 1);
        }
        for i in bpp..len {
            let avg = ((row[i - bpp] as u16 + prev[i] as u16) >> 1) as u8;
            row[i] = row[i].wrapping_add(avg);
        }
    }

    #[test]
    fn avg_bpp4_all_tiers() {
        let report = for_each_token_permutation(CompileTimePolicy::Warn, |_perm| {
            for &len in &[0, 4, 8, 12, 16, 20, 24, 100, 4096, 65536] {
                let prev: Vec<u8> = (0..len).map(|i| (i * 7 + 13) as u8).collect();
                let filtered: Vec<u8> = (0..len).map(|i| (i * 3 + 5) as u8).collect();

                let mut expected = filtered.clone();
                scalar_avg(&mut expected, &prev, 4);

                let mut actual = filtered.clone();
                super::unfilter_avg(&mut actual, &prev, 4);
                assert_eq!(actual, expected, "avg bpp=4 mismatch at len={len}");

                let mut actual_from = vec![0xBBu8; len];
                super::unfilter_avg_from(&filtered, &mut actual_from, &prev, 4);
                assert_eq!(
                    actual_from, expected,
                    "avg_from bpp=4 mismatch at len={len}"
                );
            }
        });
        eprintln!("avg bpp=4: {report}");
    }

    #[test]
    fn avg_bpp3_all_tiers() {
        let report = for_each_token_permutation(CompileTimePolicy::Warn, |_perm| {
            for &len in &[0, 3, 6, 9, 12, 15, 18, 21, 24, 30, 99, 4095, 12000] {
                let prev: Vec<u8> = (0..len).map(|i| (i * 7 + 13) as u8).collect();
                let filtered: Vec<u8> = (0..len).map(|i| (i * 3 + 5) as u8).collect();

                let mut expected = filtered.clone();
                scalar_avg(&mut expected, &prev, 3);

                let mut actual = filtered.clone();
                super::unfilter_avg(&mut actual, &prev, 3);
                assert_eq!(actual, expected, "avg bpp=3 mismatch at len={len}");

                let mut actual_from = vec![0xBBu8; len];
                super::unfilter_avg_from(&filtered, &mut actual_from, &prev, 3);
                assert_eq!(
                    actual_from, expected,
                    "avg_from bpp=3 mismatch at len={len}"
                );
            }
        });
        eprintln!("avg bpp=3: {report}");
    }

    #[test]
    fn avg_bpp1_all_tiers() {
        let report = for_each_token_permutation(CompileTimePolicy::Warn, |_perm| {
            for &len in &[0, 1, 2, 7, 15, 16, 17, 31, 32, 33, 100, 4000] {
                let prev: Vec<u8> = (0..len).map(|i| (i * 11 + 3) as u8).collect();
                let filtered: Vec<u8> = (0..len).map(|i| (i * 5 + 7) as u8).collect();

                let mut expected = filtered.clone();
                scalar_avg(&mut expected, &prev, 1);

                let mut actual = filtered.clone();
                super::unfilter_avg(&mut actual, &prev, 1);
                assert_eq!(actual, expected, "avg bpp=1 mismatch at len={len}");

                let mut actual_from = vec![0xBBu8; len];
                super::unfilter_avg_from(&filtered, &mut actual_from, &prev, 1);
                assert_eq!(
                    actual_from, expected,
                    "avg_from bpp=1 mismatch at len={len}"
                );
            }
        });
        eprintln!("avg bpp=1: {report}");
    }

    #[test]
    fn avg_other_bpp_unchanged() {
        for &bpp in &[2, 6, 8] {
            for &len in &[0, bpp, bpp * 4, bpp * 100] {
                let prev: Vec<u8> = (0..len).map(|i| (i * 11 + 3) as u8).collect();
                let filtered: Vec<u8> = (0..len).map(|i| (i * 5 + 7) as u8).collect();

                let mut expected = filtered.clone();
                scalar_avg(&mut expected, &prev, bpp);

                let mut actual = filtered.clone();
                super::unfilter_avg(&mut actual, &prev, bpp);
                assert_eq!(actual, expected, "avg bpp={bpp} mismatch at len={len}");

                let mut actual_from = vec![0xBBu8; len];
                super::unfilter_avg_from(&filtered, &mut actual_from, &prev, bpp);
                assert_eq!(
                    actual_from, expected,
                    "avg_from bpp={bpp} mismatch at len={len}"
                );
            }
        }
    }
}
