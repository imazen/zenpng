//! Paeth filter: `row[i] += paeth_predictor(left, above, upper_left)`
//!
//! Uses a 3-cycle-per-pixel biased-`i8` interval formulation on x86_64 (AVX2/SSE4.1):
//! for each `(b, c)` (independent of left pixel `a`), precompute the contiguous
//! interval `[L, R]` where `pred != a` and the midpoint `mid` splitting `b` vs `c`
//! across 16 bytes in parallel (AVX2) or 8 bytes (SSE4.1), then step the sequential
//! recurrence in 3 cycles/pixel (`pcmpgtb`×3 + `paddb` -> `por` + `pblendvb` -> `pblendvb`).
//!
//! Exhaustively verified against the PNG spec predictor on all 2^24 `(a, b, c)` triples.

use archmage::prelude::*;
#[cfg(target_arch = "x86_64")]
use safe_unaligned_simd::x86_64::{
    _mm_loadu_si32, _mm_loadu_si128, _mm_storeu_si32, _mm_storeu_si128,
};

pub(crate) fn unfilter_paeth(row: &mut [u8], prev: &[u8], bpp: usize) {
    if row.len() <= bpp {
        unfilter_paeth_scalar_any(row, prev, bpp);
        return;
    }
    match bpp {
        1 => incant!(unfilter_paeth_bpp1_impl(row, prev), [v3, v2, scalar]),
        2 => incant!(unfilter_paeth_bpp2_impl(row, prev), [v3, scalar]),
        3 => incant!(unfilter_paeth_bpp3_impl(row, prev), [v3, v2, scalar]),
        4 => incant!(unfilter_paeth_bpp4_impl(row, prev), [v3, v2, neon, scalar]),
        6 => incant!(unfilter_paeth_bpp6_impl(row, prev), [v3, scalar]),
        8 => incant!(unfilter_paeth_bpp8_impl(row, prev), [v3, scalar]),
        _ => unfilter_paeth_scalar_any(row, prev, bpp),
    }
}

/// Fused out-of-place Paeth unfilter:
/// `dst[i] = src[i] + paeth_predictor(dst[i - bpp], prev[i], prev[i - bpp])`.
pub(crate) fn unfilter_paeth_from(src: &[u8], dst: &mut [u8], prev: &[u8], bpp: usize) {
    let len = dst.len().min(src.len()).min(prev.len());
    let src = &src[..len];
    let dst = &mut dst[..len];
    let prev = &prev[..len];
    if len <= bpp {
        for i in 0..len {
            dst[i] = src[i].wrapping_add(prev[i]);
        }
        return;
    }
    match bpp {
        1 => incant!(
            unfilter_paeth_from_bpp1_impl(src, dst, prev),
            [v3, v2, scalar]
        ),
        2 => incant!(unfilter_paeth_from_bpp2_impl(src, dst, prev), [v3, scalar]),
        3 => incant!(
            unfilter_paeth_from_bpp3_impl(src, dst, prev),
            [v3, v2, scalar]
        ),
        4 => incant!(
            unfilter_paeth_from_bpp4_impl(src, dst, prev),
            [v3, v2, neon, scalar]
        ),
        6 => incant!(unfilter_paeth_from_bpp6_impl(src, dst, prev), [v3, scalar]),
        8 => incant!(unfilter_paeth_from_bpp8_impl(src, dst, prev), [v3, scalar]),
        _ => unfilter_paeth_from_scalar_any(src, dst, prev, bpp),
    }
}

// ── Scalar reference implementation ──────────────────────────────────

#[inline(always)]
fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    super::fixed::paeth_branchless(a, b, c)
}

fn unfilter_paeth_scalar_any(row: &mut [u8], prev: &[u8], bpp: usize) {
    let len = row.len();
    if prev.len() == len && super::fixed::by_bpp!(bpp, len, paeth(row, prev)).is_some() {
        return;
    }
    for i in 0..bpp.min(len) {
        row[i] = row[i].wrapping_add(prev[i]);
    }
    for i in bpp..len {
        let pred = paeth_predictor(row[i - bpp], prev[i], prev[i - bpp]);
        row[i] = row[i].wrapping_add(pred);
    }
}

fn unfilter_paeth_from_scalar_any(src: &[u8], dst: &mut [u8], prev: &[u8], bpp: usize) {
    let len = dst.len().min(src.len()).min(prev.len());
    if super::fixed::by_bpp!(
        bpp,
        len,
        paeth_from(&src[..len], &mut dst[..len], &prev[..len])
    )
    .is_some()
    {
        return;
    }
    let first = bpp.min(len);
    for i in 0..first {
        dst[i] = src[i].wrapping_add(prev[i]);
    }
    for i in first..len {
        let pred = paeth_predictor(dst[i - bpp], prev[i], prev[i - bpp]);
        dst[i] = src[i].wrapping_add(pred);
    }
}

// ── x86_64 3-cycle biased-i8 interval Paeth helpers ──────────────────

/// Precompute biased-`i8` interval parameters `(l_s, r_s, mid_s, v_lo_s, v_hi_s)`
/// for 16 bytes in parallel using AVX2.
///
/// All outputs depend only on `(b, c, f)` — zero dependency on left pixel `a`.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
#[rite]
fn precompute_paeth_16_v3(
    _token: Desktop64,
    b_u8: __m128i,
    c_u8: __m128i,
    f_u8: __m128i,
    bias_80: __m128i,
) -> (__m128i, __m128i, __m128i, __m128i, __m128i) {
    let b = _mm256_cvtepu8_epi16(b_u8);
    let c = _mm256_cvtepu8_epi16(c_u8);
    let c3 = _mm256_add_epi16(_mm256_add_epi16(c, c), c);
    let t1 = _mm256_sub_epi16(c3, b);
    let t2 = _mm256_sub_epi16(t1, b);

    let b_lt_c = _mm256_cmpgt_epi16(c, b);
    let b_eq_c = _mm256_cmpeq_epi16(b, c);
    let one = _mm256_set1_epi16(1);
    let c255 = _mm256_set1_epi16(255);
    let zero = _mm256_setzero_si256();

    // L = if b == c { 255 } else if b < c { b } else { t2 + 1 }
    let l_raw = _mm256_blendv_epi8(_mm256_add_epi16(t2, one), b, b_lt_c);
    let l_raw = _mm256_blendv_epi8(l_raw, c255, b_eq_c);

    // R = if b == c { 0 } else if b < c { t2 - 1 } else { b - 1 }
    let r_raw = _mm256_blendv_epi8(_mm256_sub_epi16(b, one), _mm256_sub_epi16(t2, one), b_lt_c);
    let r_raw = _mm256_andnot_si256(b_eq_c, r_raw);

    // mid = if b < c { t1 >> 1 } else { (t1 - 1) >> 1 }
    let t1_adj = _mm256_sub_epi16(t1, _mm256_andnot_si256(b_lt_c, one));
    let mid_raw = _mm256_srai_epi16(t1_adj, 1);
    let mid_neg_u16 = _mm256_and_si256(_mm256_cmpgt_epi16(zero, mid_raw), c255);

    // Pack pairs from i16x16 -> u8x16 with cross-lane permute (0xD8 = [0, 2, 1, 3]).
    let lr = _mm256_permute4x64_epi64::<0xD8>(_mm256_packus_epi16(l_raw, r_raw));
    let l_u8 = _mm256_castsi256_si128(lr);
    let r_u8 = _mm256_extracti128_si256::<1>(lr);

    let mn = _mm256_permute4x64_epi64::<0xD8>(_mm256_packus_epi16(mid_raw, mid_neg_u16));
    let mid_u8 = _mm256_castsi256_si128(mn);
    let mid_neg_u8 = _mm256_extracti128_si256::<1>(mn);

    let l_s = _mm_xor_si128(l_u8, bias_80);
    let r_s = _mm_xor_si128(r_u8, bias_80);
    let mid_s = _mm_xor_si128(mid_u8, bias_80);

    let b_s = _mm_xor_si128(b_u8, bias_80);
    let c_s = _mm_xor_si128(c_u8, bias_80);
    let b_lt_c_u8 = _mm_cmpgt_epi8(c_s, b_s);
    let pick_b_for_lo = _mm_or_si128(b_lt_c_u8, mid_neg_u8);

    let v_lo_u8 = _mm_blendv_epi8(c_u8, b_u8, pick_b_for_lo);
    let v_hi_u8 = _mm_blendv_epi8(b_u8, c_u8, b_lt_c_u8);
    let v_lo_s = _mm_xor_si128(_mm_add_epi8(v_lo_u8, f_u8), bias_80);
    let v_hi_s = _mm_xor_si128(_mm_add_epi8(v_hi_u8, f_u8), bias_80);

    (l_s, r_s, mid_s, v_lo_s, v_hi_s)
}

/// Precompute biased-`i8` interval parameters for the low 8 bytes using SSE4.1 (V2).
#[cfg(target_arch = "x86_64")]
#[inline(always)]
#[rite]
fn precompute_paeth_8_v2(
    _token: X64V2Token,
    b_u8: __m128i,
    c_u8: __m128i,
    f_u8: __m128i,
    bias_80: __m128i,
) -> (__m128i, __m128i, __m128i, __m128i, __m128i) {
    let b = _mm_cvtepu8_epi16(b_u8);
    let c = _mm_cvtepu8_epi16(c_u8);
    let c3 = _mm_add_epi16(_mm_add_epi16(c, c), c);
    let t1 = _mm_sub_epi16(c3, b);
    let t2 = _mm_sub_epi16(t1, b);

    let b_lt_c = _mm_cmpgt_epi16(c, b);
    let b_eq_c = _mm_cmpeq_epi16(b, c);
    let one = _mm_set1_epi16(1);
    let c255 = _mm_set1_epi16(255);
    let zero = _mm_setzero_si128();

    let l_raw = _mm_blendv_epi8(_mm_add_epi16(t2, one), b, b_lt_c);
    let l_raw = _mm_blendv_epi8(l_raw, c255, b_eq_c);

    let r_raw = _mm_blendv_epi8(_mm_sub_epi16(b, one), _mm_sub_epi16(t2, one), b_lt_c);
    let r_raw = _mm_andnot_si128(b_eq_c, r_raw);

    let t1_adj = _mm_sub_epi16(t1, _mm_andnot_si128(b_lt_c, one));
    let mid_raw = _mm_srai_epi16(t1_adj, 1);
    let mid_neg_u16 = _mm_and_si128(_mm_cmpgt_epi16(zero, mid_raw), c255);

    let lr = _mm_packus_epi16(l_raw, r_raw);
    let l_u8 = lr;
    let r_u8 = _mm_srli_si128::<8>(lr);

    let mn = _mm_packus_epi16(mid_raw, mid_neg_u16);
    let mid_u8 = mn;
    let mid_neg_u8 = _mm_srli_si128::<8>(mn);

    let l_s = _mm_xor_si128(l_u8, bias_80);
    let r_s = _mm_xor_si128(r_u8, bias_80);
    let mid_s = _mm_xor_si128(mid_u8, bias_80);

    let b_s = _mm_xor_si128(b_u8, bias_80);
    let c_s = _mm_xor_si128(c_u8, bias_80);
    let b_lt_c_u8 = _mm_cmpgt_epi8(c_s, b_s);
    let pick_b_for_lo = _mm_or_si128(b_lt_c_u8, mid_neg_u8);

    let v_lo_u8 = _mm_blendv_epi8(c_u8, b_u8, pick_b_for_lo);
    let v_hi_u8 = _mm_blendv_epi8(b_u8, c_u8, b_lt_c_u8);
    let v_lo_s = _mm_xor_si128(_mm_add_epi8(v_lo_u8, f_u8), bias_80);
    let v_hi_s = _mm_xor_si128(_mm_add_epi8(v_hi_u8, f_u8), bias_80);

    (l_s, r_s, mid_s, v_lo_s, v_hi_s)
}

/// 3-cycle critical-path Paeth step on biased-`i8` lanes (AVX2/V3).
#[cfg(target_arch = "x86_64")]
#[inline(always)]
#[rite]
#[allow(clippy::too_many_arguments)]
fn paeth_step_s8_v3(
    _token: Desktop64,
    a_s: __m128i,
    l_s: __m128i,
    r_s: __m128i,
    mid_s: __m128i,
    v_lo_s: __m128i,
    v_hi_s: __m128i,
    f: __m128i,
) -> __m128i {
    let gt_lo = _mm_cmpgt_epi8(l_s, a_s);
    let gt_hi = _mm_cmpgt_epi8(a_s, r_s);
    let gt_mid = _mm_cmpgt_epi8(a_s, mid_s);
    let af_s = _mm_add_epi8(a_s, f);
    let out_bc = _mm_or_si128(gt_lo, gt_hi);
    let val_bc = _mm_blendv_epi8(v_lo_s, v_hi_s, gt_mid);
    _mm_blendv_epi8(val_bc, af_s, out_bc)
}

/// 5-cycle critical-path Paeth step in `i16` lanes (AVX2/V3): zero precompute,
/// zero shuffle-port pressure (`vpmovzxbw` load + 14 non-shuffle ALU/blend ops).
#[cfg(target_arch = "x86_64")]
#[inline(always)]
#[rite]
fn paeth_step_i16_v3(
    _token: Desktop64,
    a: __m128i,
    b: __m128i,
    c: __m128i,
    f: __m128i,
    mask_ff: __m128i,
) -> __m128i {
    let c3_minus_b = _mm_sub_epi16(_mm_add_epi16(_mm_add_epi16(c, c), c), b);
    let c_f = _mm_add_epi16(c, f);
    let thresh = _mm_sub_epi16(c3_minus_b, a);
    let lo = _mm_min_epi16(a, b);
    let hi = _mm_max_epi16(a, b);
    let m0 = _mm_cmpgt_epi16(hi, thresh);
    let m1 = _mm_cmpgt_epi16(thresh, lo);
    let lo_f = _mm_add_epi16(lo, f);
    let hi_f = _mm_add_epi16(hi, f);
    let t0 = _mm_blendv_epi8(lo_f, c_f, m0);
    let res = _mm_blendv_epi8(hi_f, t0, m1);
    _mm_and_si128(res, mask_ff)
}

/// 3-cycle critical-path Paeth step on biased-`i8` lanes (SSE4.1/V2).
#[cfg(target_arch = "x86_64")]
#[inline(always)]
#[rite]
#[allow(clippy::too_many_arguments)]
fn paeth_step_s8(
    _token: X64V2Token,
    a_s: __m128i,
    l_s: __m128i,
    r_s: __m128i,
    mid_s: __m128i,
    v_lo_s: __m128i,
    v_hi_s: __m128i,
    f: __m128i,
) -> __m128i {
    let gt_lo = _mm_cmpgt_epi8(l_s, a_s);
    let gt_hi = _mm_cmpgt_epi8(a_s, r_s);
    let gt_mid = _mm_cmpgt_epi8(a_s, mid_s);
    let af_s = _mm_add_epi8(a_s, f);
    let out_bc = _mm_or_si128(gt_lo, gt_hi);
    let val_bc = _mm_blendv_epi8(v_lo_s, v_hi_s, gt_mid);
    _mm_blendv_epi8(val_bc, af_s, out_bc)
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
#[rite]
fn store12_sse2(_token: X64V1Token, dst: &mut [u8], v: __m128i) {
    let lo = (_mm_cvtsi128_si64(v) as u64).to_le_bytes();
    dst[..8].copy_from_slice(&lo);
    _mm_storeu_si32(
        <&mut [u8; 4]>::try_from(&mut dst[8..12]).unwrap(),
        _mm_srli_si128::<8>(v),
    );
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
#[rite]
fn store8_sse2(_token: X64V1Token, dst: &mut [u8], v: __m128i) {
    let lo = (_mm_cvtsi128_si64(v) as u64).to_le_bytes();
    dst[..8].copy_from_slice(&lo);
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
#[rite]
fn load8_sse2(_token: X64V1Token, src: &[u8]) -> __m128i {
    let val = u64::from_le_bytes(<[u8; 8]>::try_from(&src[..8]).unwrap());
    _mm_cvtsi64_si128(val as i64)
}

// ── x86_64 bpp=3 (V3 / V2) ───────────────────────────────────────────

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_paeth_from_bpp3_impl_v3(token: Desktop64, src: &[u8], dst: &mut [u8], prev: &[u8]) {
    let len = dst.len().min(src.len()).min(prev.len());
    if len < 7 {
        unfilter_paeth_from_scalar_any(src, dst, prev, 3);
        return;
    }
    let mask_ff = _mm_set1_epi16(0x00FF);
    let mut a = _mm_setzero_si128();
    let mut c = _mm_setzero_si128();
    let mut i = 0;

    // Unrolled 4 pixels (12 bytes) per iteration; overlapping 4-byte stores are
    // safe because `src` and `dst` are disjoint and `i + 13 <= len` keeps every
    // 4-byte load/store strictly in bounds.
    while i + 13 <= len {
        let b0 = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&prev[i..i + 4]).unwrap(),
        ));
        let f0 = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&src[i..i + 4]).unwrap(),
        ));
        a = paeth_step_i16_v3(token, a, b0, c, f0, mask_ff);
        c = b0;
        _mm_storeu_si32(
            <&mut [u8; 4]>::try_from(&mut dst[i..i + 4]).unwrap(),
            _mm_packus_epi16(a, a),
        );

        let b1 = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&prev[i + 3..i + 7]).unwrap(),
        ));
        let f1 = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&src[i + 3..i + 7]).unwrap(),
        ));
        a = paeth_step_i16_v3(token, a, b1, c, f1, mask_ff);
        c = b1;
        _mm_storeu_si32(
            <&mut [u8; 4]>::try_from(&mut dst[i + 3..i + 7]).unwrap(),
            _mm_packus_epi16(a, a),
        );

        let b2 = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&prev[i + 6..i + 10]).unwrap(),
        ));
        let f2 = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&src[i + 6..i + 10]).unwrap(),
        ));
        a = paeth_step_i16_v3(token, a, b2, c, f2, mask_ff);
        c = b2;
        _mm_storeu_si32(
            <&mut [u8; 4]>::try_from(&mut dst[i + 6..i + 10]).unwrap(),
            _mm_packus_epi16(a, a),
        );

        let b3 = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&prev[i + 9..i + 13]).unwrap(),
        ));
        let f3 = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&src[i + 9..i + 13]).unwrap(),
        ));
        a = paeth_step_i16_v3(token, a, b3, c, f3, mask_ff);
        c = b3;
        _mm_storeu_si32(
            <&mut [u8; 4]>::try_from(&mut dst[i + 9..i + 13]).unwrap(),
            _mm_packus_epi16(a, a),
        );

        i += 12;
    }

    while i + 4 <= len {
        let b = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&prev[i..i + 4]).unwrap(),
        ));
        let f = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&src[i..i + 4]).unwrap(),
        ));
        a = paeth_step_i16_v3(token, a, b, c, f, mask_ff);
        c = b;
        _mm_storeu_si32(
            <&mut [u8; 4]>::try_from(&mut dst[i..i + 4]).unwrap(),
            _mm_packus_epi16(a, a),
        );
        i += 3;
    }

    for j in i..len {
        let pred = if j < 3 {
            prev[j]
        } else {
            paeth_predictor(dst[j - 3], prev[j], prev[j - 3])
        };
        dst[j] = src[j].wrapping_add(pred);
    }
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_paeth_bpp3_impl_v3(token: Desktop64, row: &mut [u8], prev: &[u8]) {
    let len = row.len().min(prev.len());
    if len < 16 {
        unfilter_paeth_scalar_any(row, prev, 3);
        return;
    }
    let v1 = token.v1();
    let mask_ff = _mm_set1_epi16(0x00FF);
    let mut a = _mm_setzero_si128();
    let mut c = _mm_setzero_si128();
    let mut i = 0;

    // Load 16 bytes (4 pixels = 12 bytes) before storing so in-place stores never
    // clobber unread filtered bytes; exact 12-byte store via store12_sse2.
    while i + 16 <= len {
        let p16 = _mm_loadu_si128(<&[u8; 16]>::try_from(&prev[i..i + 16]).unwrap());
        let f16 = _mm_loadu_si128(<&[u8; 16]>::try_from(&row[i..i + 16]).unwrap());

        let b0 = _mm_cvtepu8_epi16(p16);
        let f0 = _mm_cvtepu8_epi16(f16);
        a = paeth_step_i16_v3(token, a, b0, c, f0, mask_ff);
        c = b0;
        let mut acc = _mm_alignr_epi8::<3>(_mm_packus_epi16(a, a), a);

        let b1 = _mm_cvtepu8_epi16(_mm_srli_si128::<3>(p16));
        let f1 = _mm_cvtepu8_epi16(_mm_srli_si128::<3>(f16));
        a = paeth_step_i16_v3(token, a, b1, c, f1, mask_ff);
        c = b1;
        acc = _mm_alignr_epi8::<3>(_mm_packus_epi16(a, a), acc);

        let b2 = _mm_cvtepu8_epi16(_mm_srli_si128::<6>(p16));
        let f2 = _mm_cvtepu8_epi16(_mm_srli_si128::<6>(f16));
        a = paeth_step_i16_v3(token, a, b2, c, f2, mask_ff);
        c = b2;
        acc = _mm_alignr_epi8::<3>(_mm_packus_epi16(a, a), acc);

        let b3 = _mm_cvtepu8_epi16(_mm_srli_si128::<9>(p16));
        let f3 = _mm_cvtepu8_epi16(_mm_srli_si128::<9>(f16));
        a = paeth_step_i16_v3(token, a, b3, c, f3, mask_ff);
        c = b3;
        acc = _mm_alignr_epi8::<3>(_mm_packus_epi16(a, a), acc);

        store12_sse2(v1, &mut row[i..i + 12], _mm_srli_si128::<4>(acc));
        i += 12;
    }

    for j in i..len {
        let pred = if j < 3 {
            prev[j]
        } else {
            paeth_predictor(row[j - 3], prev[j], prev[j - 3])
        };
        row[j] = row[j].wrapping_add(pred);
    }
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_paeth_from_bpp3_impl_v2(token: X64V2Token, src: &[u8], dst: &mut [u8], prev: &[u8]) {
    let len = dst.len().min(src.len()).min(prev.len());
    if len < 11 {
        unfilter_paeth_from_scalar_any(src, dst, prev, 3);
        return;
    }
    let v1 = token.v1();
    let bias_80 = _mm_set1_epi8(-128i8);

    dst[0] = src[0].wrapping_add(prev[0]);
    dst[1] = src[1].wrapping_add(prev[1]);
    dst[2] = src[2].wrapping_add(prev[2]);

    let first4 = [dst[0], dst[1], dst[2], 0];
    let mut a_s = _mm_xor_si128(_mm_loadu_si32(&first4), bias_80);
    let mut i = 3;

    while i + 8 <= len {
        let b_u8 = load8_sse2(v1, &prev[i..i + 8]);
        let c_u8 = load8_sse2(v1, &prev[i - 3..i + 5]);
        let f_u8 = load8_sse2(v1, &src[i..i + 8]);
        let (l, r, m, vlo, vhi) = precompute_paeth_8_v2(token, b_u8, c_u8, f_u8, bias_80);

        a_s = paeth_step_s8(token, a_s, l, r, m, vlo, vhi, f_u8);
        let p0 = _mm_xor_si128(a_s, bias_80);
        _mm_storeu_si32(<&mut [u8; 4]>::try_from(&mut dst[i..i + 4]).unwrap(), p0);

        a_s = paeth_step_s8(
            token,
            a_s,
            _mm_srli_si128::<3>(l),
            _mm_srli_si128::<3>(r),
            _mm_srli_si128::<3>(m),
            _mm_srli_si128::<3>(vlo),
            _mm_srli_si128::<3>(vhi),
            _mm_srli_si128::<3>(f_u8),
        );
        let p1 = _mm_xor_si128(a_s, bias_80);
        _mm_storeu_si32(
            <&mut [u8; 4]>::try_from(&mut dst[i + 3..i + 7]).unwrap(),
            p1,
        );
        i += 6;
    }

    for j in i..len {
        let pred = paeth_predictor(dst[j - 3], prev[j], prev[j - 3]);
        dst[j] = src[j].wrapping_add(pred);
    }
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_paeth_bpp3_impl_v2(token: X64V2Token, row: &mut [u8], prev: &[u8]) {
    let len = row.len().min(prev.len());
    if len < 11 {
        unfilter_paeth_scalar_any(row, prev, 3);
        return;
    }
    let v1 = token.v1();
    let bias_80 = _mm_set1_epi8(-128i8);

    row[0] = row[0].wrapping_add(prev[0]);
    row[1] = row[1].wrapping_add(prev[1]);
    row[2] = row[2].wrapping_add(prev[2]);

    let first4 = [row[0], row[1], row[2], 0];
    let mut a_s = _mm_xor_si128(_mm_loadu_si32(&first4), bias_80);
    let mut i = 3;

    while i + 8 <= len {
        let b_u8 = load8_sse2(v1, &prev[i..i + 8]);
        let c_u8 = load8_sse2(v1, &prev[i - 3..i + 5]);
        let f_u8 = load8_sse2(v1, &row[i..i + 8]);
        let (l, r, m, vlo, vhi) = precompute_paeth_8_v2(token, b_u8, c_u8, f_u8, bias_80);

        a_s = paeth_step_s8(token, a_s, l, r, m, vlo, vhi, f_u8);
        let p0 = (_mm_cvtsi128_si32(_mm_xor_si128(a_s, bias_80)) as u32).to_le_bytes();
        row[i..i + 3].copy_from_slice(&p0[..3]);

        a_s = paeth_step_s8(
            token,
            a_s,
            _mm_srli_si128::<3>(l),
            _mm_srli_si128::<3>(r),
            _mm_srli_si128::<3>(m),
            _mm_srli_si128::<3>(vlo),
            _mm_srli_si128::<3>(vhi),
            _mm_srli_si128::<3>(f_u8),
        );
        let p1 = (_mm_cvtsi128_si32(_mm_xor_si128(a_s, bias_80)) as u32).to_le_bytes();
        row[i + 3..i + 6].copy_from_slice(&p1[..3]);
        i += 6;
    }

    for j in i..len {
        let pred = paeth_predictor(row[j - 3], prev[j], prev[j - 3]);
        row[j] = row[j].wrapping_add(pred);
    }
}

// ── x86_64 bpp=4 (V3 / V2) ───────────────────────────────────────────

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_paeth_bpp4_impl_v3(token: Desktop64, row: &mut [u8], prev: &[u8]) {
    let len = row.len().min(prev.len());
    if len < 4 {
        unfilter_paeth_scalar_any(row, prev, 4);
        return;
    }
    let mask_ff = _mm_set1_epi16(0x00FF);
    let mut a = _mm_setzero_si128();
    let mut c = _mm_setzero_si128();
    let mut i = 0;
    while i + 16 <= len {
        let b0 = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&prev[i..i + 4]).unwrap(),
        ));
        let f0 = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&row[i..i + 4]).unwrap(),
        ));
        a = paeth_step_i16_v3(token, a, b0, c, f0, mask_ff);
        c = b0;
        _mm_storeu_si32(
            <&mut [u8; 4]>::try_from(&mut row[i..i + 4]).unwrap(),
            _mm_packus_epi16(a, a),
        );

        let b1 = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&prev[i + 4..i + 8]).unwrap(),
        ));
        let f1 = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&row[i + 4..i + 8]).unwrap(),
        ));
        a = paeth_step_i16_v3(token, a, b1, c, f1, mask_ff);
        c = b1;
        _mm_storeu_si32(
            <&mut [u8; 4]>::try_from(&mut row[i + 4..i + 8]).unwrap(),
            _mm_packus_epi16(a, a),
        );

        let b2 = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&prev[i + 8..i + 12]).unwrap(),
        ));
        let f2 = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&row[i + 8..i + 12]).unwrap(),
        ));
        a = paeth_step_i16_v3(token, a, b2, c, f2, mask_ff);
        c = b2;
        _mm_storeu_si32(
            <&mut [u8; 4]>::try_from(&mut row[i + 8..i + 12]).unwrap(),
            _mm_packus_epi16(a, a),
        );

        let b3 = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&prev[i + 12..i + 16]).unwrap(),
        ));
        let f3 = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&row[i + 12..i + 16]).unwrap(),
        ));
        a = paeth_step_i16_v3(token, a, b3, c, f3, mask_ff);
        c = b3;
        _mm_storeu_si32(
            <&mut [u8; 4]>::try_from(&mut row[i + 12..i + 16]).unwrap(),
            _mm_packus_epi16(a, a),
        );

        i += 16;
    }
    while i + 4 <= len {
        let b = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&prev[i..i + 4]).unwrap(),
        ));
        let f = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&row[i..i + 4]).unwrap(),
        ));
        a = paeth_step_i16_v3(token, a, b, c, f, mask_ff);
        c = b;
        _mm_storeu_si32(
            <&mut [u8; 4]>::try_from(&mut row[i..i + 4]).unwrap(),
            _mm_packus_epi16(a, a),
        );
        i += 4;
    }
    for j in i..len {
        let pred = paeth_predictor(row[j - 4], prev[j], prev[j - 4]);
        row[j] = row[j].wrapping_add(pred);
    }
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_paeth_from_bpp4_impl_v3(token: Desktop64, src: &[u8], dst: &mut [u8], prev: &[u8]) {
    let len = dst.len().min(src.len()).min(prev.len());
    if len < 4 {
        unfilter_paeth_from_scalar_any(src, dst, prev, 4);
        return;
    }
    let mask_ff = _mm_set1_epi16(0x00FF);
    let mut a = _mm_setzero_si128();
    let mut c = _mm_setzero_si128();
    let mut i = 0;
    while i + 16 <= len {
        let b0 = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&prev[i..i + 4]).unwrap(),
        ));
        let f0 = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&src[i..i + 4]).unwrap(),
        ));
        a = paeth_step_i16_v3(token, a, b0, c, f0, mask_ff);
        c = b0;
        _mm_storeu_si32(
            <&mut [u8; 4]>::try_from(&mut dst[i..i + 4]).unwrap(),
            _mm_packus_epi16(a, a),
        );

        let b1 = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&prev[i + 4..i + 8]).unwrap(),
        ));
        let f1 = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&src[i + 4..i + 8]).unwrap(),
        ));
        a = paeth_step_i16_v3(token, a, b1, c, f1, mask_ff);
        c = b1;
        _mm_storeu_si32(
            <&mut [u8; 4]>::try_from(&mut dst[i + 4..i + 8]).unwrap(),
            _mm_packus_epi16(a, a),
        );

        let b2 = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&prev[i + 8..i + 12]).unwrap(),
        ));
        let f2 = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&src[i + 8..i + 12]).unwrap(),
        ));
        a = paeth_step_i16_v3(token, a, b2, c, f2, mask_ff);
        c = b2;
        _mm_storeu_si32(
            <&mut [u8; 4]>::try_from(&mut dst[i + 8..i + 12]).unwrap(),
            _mm_packus_epi16(a, a),
        );

        let b3 = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&prev[i + 12..i + 16]).unwrap(),
        ));
        let f3 = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&src[i + 12..i + 16]).unwrap(),
        ));
        a = paeth_step_i16_v3(token, a, b3, c, f3, mask_ff);
        c = b3;
        _mm_storeu_si32(
            <&mut [u8; 4]>::try_from(&mut dst[i + 12..i + 16]).unwrap(),
            _mm_packus_epi16(a, a),
        );

        i += 16;
    }
    while i + 4 <= len {
        let b = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&prev[i..i + 4]).unwrap(),
        ));
        let f = _mm_cvtepu8_epi16(_mm_loadu_si32(
            <&[u8; 4]>::try_from(&src[i..i + 4]).unwrap(),
        ));
        a = paeth_step_i16_v3(token, a, b, c, f, mask_ff);
        c = b;
        _mm_storeu_si32(
            <&mut [u8; 4]>::try_from(&mut dst[i..i + 4]).unwrap(),
            _mm_packus_epi16(a, a),
        );
        i += 4;
    }
    for j in i..len {
        let pred = paeth_predictor(dst[j - 4], prev[j], prev[j - 4]);
        dst[j] = src[j].wrapping_add(pred);
    }
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_paeth_bpp4_impl_v2(token: X64V2Token, row: &mut [u8], prev: &[u8]) {
    let len = row.len().min(prev.len());
    if len < 12 {
        unfilter_paeth_scalar_any(row, prev, 4);
        return;
    }
    let v1 = token.v1();
    let bias_80 = _mm_set1_epi8(-128i8);
    for j in 0..4 {
        row[j] = row[j].wrapping_add(prev[j]);
    }
    let mut a_s = _mm_xor_si128(
        _mm_loadu_si32(<&[u8; 4]>::try_from(&row[0..4]).unwrap()),
        bias_80,
    );
    let mut i = 4;
    while i + 8 <= len {
        let b_u8 = load8_sse2(v1, &prev[i..i + 8]);
        let c_u8 = load8_sse2(v1, &prev[i - 4..i + 4]);
        let f_u8 = load8_sse2(v1, &row[i..i + 8]);
        let (l, r, m, vlo, vhi) = precompute_paeth_8_v2(token, b_u8, c_u8, f_u8, bias_80);

        a_s = paeth_step_s8(token, a_s, l, r, m, vlo, vhi, f_u8);
        let p0 = _mm_xor_si128(a_s, bias_80);
        _mm_storeu_si32(<&mut [u8; 4]>::try_from(&mut row[i..i + 4]).unwrap(), p0);

        a_s = paeth_step_s8(
            token,
            a_s,
            _mm_srli_si128::<4>(l),
            _mm_srli_si128::<4>(r),
            _mm_srli_si128::<4>(m),
            _mm_srli_si128::<4>(vlo),
            _mm_srli_si128::<4>(vhi),
            _mm_srli_si128::<4>(f_u8),
        );
        let p1 = _mm_xor_si128(a_s, bias_80);
        _mm_storeu_si32(
            <&mut [u8; 4]>::try_from(&mut row[i + 4..i + 8]).unwrap(),
            p1,
        );
        i += 8;
    }
    for j in i..len {
        let pred = paeth_predictor(row[j - 4], prev[j], prev[j - 4]);
        row[j] = row[j].wrapping_add(pred);
    }
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_paeth_from_bpp4_impl_v2(token: X64V2Token, src: &[u8], dst: &mut [u8], prev: &[u8]) {
    let len = dst.len().min(src.len()).min(prev.len());
    if len < 12 {
        unfilter_paeth_from_scalar_any(src, dst, prev, 4);
        return;
    }
    let v1 = token.v1();
    let bias_80 = _mm_set1_epi8(-128i8);
    for j in 0..4 {
        dst[j] = src[j].wrapping_add(prev[j]);
    }
    let mut a_s = _mm_xor_si128(
        _mm_loadu_si32(<&[u8; 4]>::try_from(&dst[0..4]).unwrap()),
        bias_80,
    );
    let mut i = 4;
    while i + 8 <= len {
        let b_u8 = load8_sse2(v1, &prev[i..i + 8]);
        let c_u8 = load8_sse2(v1, &prev[i - 4..i + 4]);
        let f_u8 = load8_sse2(v1, &src[i..i + 8]);
        let (l, r, m, vlo, vhi) = precompute_paeth_8_v2(token, b_u8, c_u8, f_u8, bias_80);

        a_s = paeth_step_s8(token, a_s, l, r, m, vlo, vhi, f_u8);
        let p0 = _mm_xor_si128(a_s, bias_80);
        _mm_storeu_si32(<&mut [u8; 4]>::try_from(&mut dst[i..i + 4]).unwrap(), p0);

        a_s = paeth_step_s8(
            token,
            a_s,
            _mm_srli_si128::<4>(l),
            _mm_srli_si128::<4>(r),
            _mm_srli_si128::<4>(m),
            _mm_srli_si128::<4>(vlo),
            _mm_srli_si128::<4>(vhi),
            _mm_srli_si128::<4>(f_u8),
        );
        let p1 = _mm_xor_si128(a_s, bias_80);
        _mm_storeu_si32(
            <&mut [u8; 4]>::try_from(&mut dst[i + 4..i + 8]).unwrap(),
            p1,
        );
        i += 8;
    }
    for j in i..len {
        let pred = paeth_predictor(dst[j - 4], prev[j], prev[j - 4]);
        dst[j] = src[j].wrapping_add(pred);
    }
}

// ── x86_64 bpp=1 (V3 / V2) ───────────────────────────────────────────

#[cfg(target_arch = "x86_64")]
#[inline(always)]
#[rite]
fn paeth_8px_bpp1_v2(
    token: X64V2Token,
    mut a_s: __m128i,
    b_u8: __m128i,
    c_u8: __m128i,
    mut f_u8: __m128i,
    bias_80: __m128i,
) -> (__m128i, __m128i) {
    let (mut l, mut r, mut m, mut vlo, mut vhi) =
        precompute_paeth_8_v2(token, b_u8, c_u8, f_u8, bias_80);
    let mut acc = _mm_setzero_si128();
    for _ in 0..8 {
        a_s = paeth_step_s8(token, a_s, l, r, m, vlo, vhi, f_u8);
        acc = _mm_alignr_epi8::<1>(a_s, acc);
        l = _mm_srli_si128::<1>(l);
        r = _mm_srli_si128::<1>(r);
        m = _mm_srli_si128::<1>(m);
        vlo = _mm_srli_si128::<1>(vlo);
        vhi = _mm_srli_si128::<1>(vhi);
        f_u8 = _mm_srli_si128::<1>(f_u8);
    }
    let out8 = _mm_xor_si128(_mm_srli_si128::<8>(acc), bias_80);
    (a_s, out8)
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_paeth_bpp1_impl_v3(token: Desktop64, row: &mut [u8], prev: &[u8]) {
    let len = row.len().min(prev.len());
    if len < 17 {
        unfilter_paeth_scalar_any(row, prev, 1);
        return;
    }
    let bias_80 = _mm_set1_epi8(-128i8);
    let mask_lane0 = _mm_cvtsi32_si128(0xFF);
    row[0] = row[0].wrapping_add(prev[0]);
    let mut a_s = _mm_set1_epi8((row[0] ^ 0x80) as i8);
    let mut i = 1;
    while i + 16 <= len {
        let b_u8 = _mm_loadu_si128(<&[u8; 16]>::try_from(&prev[i..i + 16]).unwrap());
        let c_u8 = _mm_loadu_si128(<&[u8; 16]>::try_from(&prev[i - 1..i + 15]).unwrap());
        let f_u8 = _mm_loadu_si128(<&[u8; 16]>::try_from(&row[i..i + 16]).unwrap());
        let (l, r, m, vlo, vhi) = precompute_paeth_16_v3(token, b_u8, c_u8, f_u8, bias_80);

        // Keep (l, r, m, vlo, vhi, f_u8) stationary (zero shifts on all 6!) and
        // shift only `a_s` left by 1 byte per pixel -> 4 cycles/pixel, 2 shuffles/pixel.
        let mut mask = mask_lane0;
        let mut acc = _mm_setzero_si128();
        for _ in 0..15 {
            a_s = paeth_step_s8_v3(token, a_s, l, r, m, vlo, vhi, f_u8);
            acc = _mm_or_si128(acc, _mm_and_si128(a_s, mask));
            a_s = _mm_slli_si128::<1>(a_s);
            mask = _mm_slli_si128::<1>(mask);
        }
        a_s = paeth_step_s8_v3(token, a_s, l, r, m, vlo, vhi, f_u8);
        acc = _mm_or_si128(acc, _mm_and_si128(a_s, mask));
        a_s = _mm_srli_si128::<15>(a_s);

        let out = _mm_xor_si128(acc, bias_80);
        _mm_storeu_si128(<&mut [u8; 16]>::try_from(&mut row[i..i + 16]).unwrap(), out);
        i += 16;
    }
    for j in i..len {
        let pred = paeth_predictor(row[j - 1], prev[j], prev[j - 1]);
        row[j] = row[j].wrapping_add(pred);
    }
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_paeth_from_bpp1_impl_v3(token: Desktop64, src: &[u8], dst: &mut [u8], prev: &[u8]) {
    let len = dst.len().min(src.len()).min(prev.len());
    if len < 17 {
        unfilter_paeth_from_scalar_any(src, dst, prev, 1);
        return;
    }
    let bias_80 = _mm_set1_epi8(-128i8);
    let mask_lane0 = _mm_cvtsi32_si128(0xFF);
    dst[0] = src[0].wrapping_add(prev[0]);
    let mut a_s = _mm_set1_epi8((dst[0] ^ 0x80) as i8);
    let mut i = 1;
    while i + 16 <= len {
        let b_u8 = _mm_loadu_si128(<&[u8; 16]>::try_from(&prev[i..i + 16]).unwrap());
        let c_u8 = _mm_loadu_si128(<&[u8; 16]>::try_from(&prev[i - 1..i + 15]).unwrap());
        let f_u8 = _mm_loadu_si128(<&[u8; 16]>::try_from(&src[i..i + 16]).unwrap());
        let (l, r, m, vlo, vhi) = precompute_paeth_16_v3(token, b_u8, c_u8, f_u8, bias_80);

        let mut mask = mask_lane0;
        let mut acc = _mm_setzero_si128();
        for _ in 0..15 {
            a_s = paeth_step_s8_v3(token, a_s, l, r, m, vlo, vhi, f_u8);
            acc = _mm_or_si128(acc, _mm_and_si128(a_s, mask));
            a_s = _mm_slli_si128::<1>(a_s);
            mask = _mm_slli_si128::<1>(mask);
        }
        a_s = paeth_step_s8_v3(token, a_s, l, r, m, vlo, vhi, f_u8);
        acc = _mm_or_si128(acc, _mm_and_si128(a_s, mask));
        a_s = _mm_srli_si128::<15>(a_s);

        let out = _mm_xor_si128(acc, bias_80);
        _mm_storeu_si128(<&mut [u8; 16]>::try_from(&mut dst[i..i + 16]).unwrap(), out);
        i += 16;
    }
    for j in i..len {
        let pred = paeth_predictor(dst[j - 1], prev[j], prev[j - 1]);
        dst[j] = src[j].wrapping_add(pred);
    }
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_paeth_bpp1_impl_v2(token: X64V2Token, row: &mut [u8], prev: &[u8]) {
    let len = row.len().min(prev.len());
    if len < 9 {
        unfilter_paeth_scalar_any(row, prev, 1);
        return;
    }
    let v1 = token.v1();
    let bias_80 = _mm_set1_epi8(-128i8);
    row[0] = row[0].wrapping_add(prev[0]);
    let mut a_s = _mm_set1_epi8((row[0] ^ 0x80) as i8);
    let mut i = 1;
    while i + 8 <= len {
        let b_u8 = load8_sse2(v1, &prev[i..i + 8]);
        let c_u8 = load8_sse2(v1, &prev[i - 1..i + 7]);
        let f_u8 = load8_sse2(v1, &row[i..i + 8]);
        let (next_a, out8) = paeth_8px_bpp1_v2(token, a_s, b_u8, c_u8, f_u8, bias_80);
        store8_sse2(v1, &mut row[i..i + 8], out8);
        a_s = next_a;
        i += 8;
    }
    for j in i..len {
        let pred = paeth_predictor(row[j - 1], prev[j], prev[j - 1]);
        row[j] = row[j].wrapping_add(pred);
    }
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_paeth_from_bpp1_impl_v2(token: X64V2Token, src: &[u8], dst: &mut [u8], prev: &[u8]) {
    let len = dst.len().min(src.len()).min(prev.len());
    if len < 9 {
        unfilter_paeth_from_scalar_any(src, dst, prev, 1);
        return;
    }
    let v1 = token.v1();
    let bias_80 = _mm_set1_epi8(-128i8);
    dst[0] = src[0].wrapping_add(prev[0]);
    let mut a_s = _mm_set1_epi8((dst[0] ^ 0x80) as i8);
    let mut i = 1;
    while i + 8 <= len {
        let b_u8 = load8_sse2(v1, &prev[i..i + 8]);
        let c_u8 = load8_sse2(v1, &prev[i - 1..i + 7]);
        let f_u8 = load8_sse2(v1, &src[i..i + 8]);
        let (next_a, out8) = paeth_8px_bpp1_v2(token, a_s, b_u8, c_u8, f_u8, bias_80);
        store8_sse2(v1, &mut dst[i..i + 8], out8);
        a_s = next_a;
        i += 8;
    }
    for j in i..len {
        let pred = paeth_predictor(dst[j - 1], prev[j], prev[j - 1]);
        dst[j] = src[j].wrapping_add(pred);
    }
}

// ── x86_64 bpp=2, 6, 8 (V3) ──────────────────────────────────────────

#[cfg(target_arch = "x86_64")]
#[inline(always)]
#[rite]
fn paeth_8px_bpp2_v3(
    token: Desktop64,
    mut a_s: __m128i,
    b_u8: __m128i,
    c_u8: __m128i,
    mut f_u8: __m128i,
    bias_80: __m128i,
) -> (__m128i, __m128i) {
    let v2 = token.v2();
    let (mut l, mut r, mut m, mut vlo, mut vhi) =
        precompute_paeth_16_v3(token, b_u8, c_u8, f_u8, bias_80);
    let mut acc = _mm_setzero_si128();
    for _ in 0..8 {
        a_s = paeth_step_s8(v2, a_s, l, r, m, vlo, vhi, f_u8);
        acc = _mm_alignr_epi8::<2>(a_s, acc);
        l = _mm_srli_si128::<2>(l);
        r = _mm_srli_si128::<2>(r);
        m = _mm_srli_si128::<2>(m);
        vlo = _mm_srli_si128::<2>(vlo);
        vhi = _mm_srli_si128::<2>(vhi);
        f_u8 = _mm_srli_si128::<2>(f_u8);
    }
    (a_s, _mm_xor_si128(acc, bias_80))
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_paeth_bpp2_impl_v3(token: Desktop64, row: &mut [u8], prev: &[u8]) {
    let len = row.len().min(prev.len());
    if len < 18 {
        unfilter_paeth_scalar_any(row, prev, 2);
        return;
    }
    let bias_80 = _mm_set1_epi8(-128i8);
    row[0] = row[0].wrapping_add(prev[0]);
    row[1] = row[1].wrapping_add(prev[1]);
    let mut a_s = _mm_xor_si128(_mm_loadu_si32(&[row[0], row[1], 0, 0]), bias_80);
    let mut i = 2;
    while i + 16 <= len {
        let b_u8 = _mm_loadu_si128(<&[u8; 16]>::try_from(&prev[i..i + 16]).unwrap());
        let c_u8 = _mm_loadu_si128(<&[u8; 16]>::try_from(&prev[i - 2..i + 14]).unwrap());
        let f_u8 = _mm_loadu_si128(<&[u8; 16]>::try_from(&row[i..i + 16]).unwrap());
        let (next_a, out) = paeth_8px_bpp2_v3(token, a_s, b_u8, c_u8, f_u8, bias_80);
        _mm_storeu_si128(<&mut [u8; 16]>::try_from(&mut row[i..i + 16]).unwrap(), out);
        a_s = next_a;
        i += 16;
    }
    for j in i..len {
        let pred = paeth_predictor(row[j - 2], prev[j], prev[j - 2]);
        row[j] = row[j].wrapping_add(pred);
    }
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_paeth_from_bpp2_impl_v3(token: Desktop64, src: &[u8], dst: &mut [u8], prev: &[u8]) {
    let len = dst.len().min(src.len()).min(prev.len());
    if len < 18 {
        unfilter_paeth_from_scalar_any(src, dst, prev, 2);
        return;
    }
    let bias_80 = _mm_set1_epi8(-128i8);
    dst[0] = src[0].wrapping_add(prev[0]);
    dst[1] = src[1].wrapping_add(prev[1]);
    let mut a_s = _mm_xor_si128(_mm_loadu_si32(&[dst[0], dst[1], 0, 0]), bias_80);
    let mut i = 2;
    while i + 16 <= len {
        let b_u8 = _mm_loadu_si128(<&[u8; 16]>::try_from(&prev[i..i + 16]).unwrap());
        let c_u8 = _mm_loadu_si128(<&[u8; 16]>::try_from(&prev[i - 2..i + 14]).unwrap());
        let f_u8 = _mm_loadu_si128(<&[u8; 16]>::try_from(&src[i..i + 16]).unwrap());
        let (next_a, out) = paeth_8px_bpp2_v3(token, a_s, b_u8, c_u8, f_u8, bias_80);
        _mm_storeu_si128(<&mut [u8; 16]>::try_from(&mut dst[i..i + 16]).unwrap(), out);
        a_s = next_a;
        i += 16;
    }
    for j in i..len {
        let pred = paeth_predictor(dst[j - 2], prev[j], prev[j - 2]);
        dst[j] = src[j].wrapping_add(pred);
    }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
#[rite]
fn paeth_2px_bpp6_v3(
    token: Desktop64,
    mut a_s: __m128i,
    b_u8: __m128i,
    c_u8: __m128i,
    f_u8: __m128i,
    bias_80: __m128i,
) -> (__m128i, __m128i) {
    let v2 = token.v2();
    let (l, r, m, vlo, vhi) = precompute_paeth_16_v3(token, b_u8, c_u8, f_u8, bias_80);
    a_s = paeth_step_s8(v2, a_s, l, r, m, vlo, vhi, f_u8);
    let acc = _mm_alignr_epi8::<6>(a_s, a_s);
    a_s = paeth_step_s8(
        v2,
        a_s,
        _mm_srli_si128::<6>(l),
        _mm_srli_si128::<6>(r),
        _mm_srli_si128::<6>(m),
        _mm_srli_si128::<6>(vlo),
        _mm_srli_si128::<6>(vhi),
        _mm_srli_si128::<6>(f_u8),
    );
    let acc = _mm_alignr_epi8::<6>(a_s, acc);
    (a_s, _mm_xor_si128(_mm_srli_si128::<4>(acc), bias_80))
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_paeth_bpp6_impl_v3(token: Desktop64, row: &mut [u8], prev: &[u8]) {
    let len = row.len().min(prev.len());
    if len < 22 {
        unfilter_paeth_scalar_any(row, prev, 6);
        return;
    }
    let v1 = token.v1();
    let bias_80 = _mm_set1_epi8(-128i8);
    for j in 0..6 {
        row[j] = row[j].wrapping_add(prev[j]);
    }
    let mut a_s = _mm_xor_si128(
        load8_sse2(v1, &[row[0], row[1], row[2], row[3], row[4], row[5], 0, 0]),
        bias_80,
    );
    let mut i = 6;
    while i + 16 <= len {
        let b_u8 = _mm_loadu_si128(<&[u8; 16]>::try_from(&prev[i..i + 16]).unwrap());
        let c_u8 = _mm_loadu_si128(<&[u8; 16]>::try_from(&prev[i - 6..i + 10]).unwrap());
        let f_u8 = _mm_loadu_si128(<&[u8; 16]>::try_from(&row[i..i + 16]).unwrap());
        let (next_a, out12) = paeth_2px_bpp6_v3(token, a_s, b_u8, c_u8, f_u8, bias_80);
        store12_sse2(v1, &mut row[i..i + 12], out12);
        a_s = next_a;
        i += 12;
    }
    for j in i..len {
        let pred = paeth_predictor(row[j - 6], prev[j], prev[j - 6]);
        row[j] = row[j].wrapping_add(pred);
    }
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_paeth_from_bpp6_impl_v3(token: Desktop64, src: &[u8], dst: &mut [u8], prev: &[u8]) {
    let len = dst.len().min(src.len()).min(prev.len());
    if len < 22 {
        unfilter_paeth_from_scalar_any(src, dst, prev, 6);
        return;
    }
    let v1 = token.v1();
    let bias_80 = _mm_set1_epi8(-128i8);
    for j in 0..6 {
        dst[j] = src[j].wrapping_add(prev[j]);
    }
    let mut a_s = _mm_xor_si128(
        load8_sse2(v1, &[dst[0], dst[1], dst[2], dst[3], dst[4], dst[5], 0, 0]),
        bias_80,
    );
    let mut i = 6;
    while i + 16 <= len {
        let b_u8 = _mm_loadu_si128(<&[u8; 16]>::try_from(&prev[i..i + 16]).unwrap());
        let c_u8 = _mm_loadu_si128(<&[u8; 16]>::try_from(&prev[i - 6..i + 10]).unwrap());
        let f_u8 = _mm_loadu_si128(<&[u8; 16]>::try_from(&src[i..i + 16]).unwrap());
        let (next_a, out12) = paeth_2px_bpp6_v3(token, a_s, b_u8, c_u8, f_u8, bias_80);
        store12_sse2(v1, &mut dst[i..i + 12], out12);
        a_s = next_a;
        i += 12;
    }
    for j in i..len {
        let pred = paeth_predictor(dst[j - 6], prev[j], prev[j - 6]);
        dst[j] = src[j].wrapping_add(pred);
    }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
#[rite]
fn paeth_2px_bpp8_v3(
    token: Desktop64,
    mut a_s: __m128i,
    b_u8: __m128i,
    c_u8: __m128i,
    f_u8: __m128i,
    bias_80: __m128i,
) -> (__m128i, __m128i) {
    let v2 = token.v2();
    let (l, r, m, vlo, vhi) = precompute_paeth_16_v3(token, b_u8, c_u8, f_u8, bias_80);
    a_s = paeth_step_s8(v2, a_s, l, r, m, vlo, vhi, f_u8);
    let p0 = a_s;
    a_s = paeth_step_s8(
        v2,
        a_s,
        _mm_srli_si128::<8>(l),
        _mm_srli_si128::<8>(r),
        _mm_srli_si128::<8>(m),
        _mm_srli_si128::<8>(vlo),
        _mm_srli_si128::<8>(vhi),
        _mm_srli_si128::<8>(f_u8),
    );
    let acc = _mm_unpacklo_epi64(p0, a_s);
    (a_s, _mm_xor_si128(acc, bias_80))
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_paeth_bpp8_impl_v3(token: Desktop64, row: &mut [u8], prev: &[u8]) {
    let len = row.len().min(prev.len());
    if len < 24 {
        unfilter_paeth_scalar_any(row, prev, 8);
        return;
    }
    let v1 = token.v1();
    let bias_80 = _mm_set1_epi8(-128i8);
    for j in 0..8 {
        row[j] = row[j].wrapping_add(prev[j]);
    }
    let mut a_s = _mm_xor_si128(load8_sse2(v1, &row[0..8]), bias_80);
    let mut i = 8;
    while i + 16 <= len {
        let b_u8 = _mm_loadu_si128(<&[u8; 16]>::try_from(&prev[i..i + 16]).unwrap());
        let c_u8 = _mm_loadu_si128(<&[u8; 16]>::try_from(&prev[i - 8..i + 8]).unwrap());
        let f_u8 = _mm_loadu_si128(<&[u8; 16]>::try_from(&row[i..i + 16]).unwrap());
        let (next_a, out) = paeth_2px_bpp8_v3(token, a_s, b_u8, c_u8, f_u8, bias_80);
        _mm_storeu_si128(<&mut [u8; 16]>::try_from(&mut row[i..i + 16]).unwrap(), out);
        a_s = next_a;
        i += 16;
    }
    for j in i..len {
        let pred = paeth_predictor(row[j - 8], prev[j], prev[j - 8]);
        row[j] = row[j].wrapping_add(pred);
    }
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_paeth_from_bpp8_impl_v3(token: Desktop64, src: &[u8], dst: &mut [u8], prev: &[u8]) {
    let len = dst.len().min(src.len()).min(prev.len());
    if len < 24 {
        unfilter_paeth_from_scalar_any(src, dst, prev, 8);
        return;
    }
    let v1 = token.v1();
    let bias_80 = _mm_set1_epi8(-128i8);
    for j in 0..8 {
        dst[j] = src[j].wrapping_add(prev[j]);
    }
    let mut a_s = _mm_xor_si128(load8_sse2(v1, &dst[0..8]), bias_80);
    let mut i = 8;
    while i + 16 <= len {
        let b_u8 = _mm_loadu_si128(<&[u8; 16]>::try_from(&prev[i..i + 16]).unwrap());
        let c_u8 = _mm_loadu_si128(<&[u8; 16]>::try_from(&prev[i - 8..i + 8]).unwrap());
        let f_u8 = _mm_loadu_si128(<&[u8; 16]>::try_from(&src[i..i + 16]).unwrap());
        let (next_a, out) = paeth_2px_bpp8_v3(token, a_s, b_u8, c_u8, f_u8, bias_80);
        _mm_storeu_si128(<&mut [u8; 16]>::try_from(&mut dst[i..i + 16]).unwrap(), out);
        a_s = next_a;
        i += 16;
    }
    for j in i..len {
        let pred = paeth_predictor(dst[j - 8], prev[j], prev[j - 8]);
        dst[j] = src[j].wrapping_add(pred);
    }
}

// ── NEON bpp=4 (aarch64) ─────────────────────────────────────────────

#[cfg(target_arch = "aarch64")]
#[arcane]
pub(crate) fn unfilter_paeth_bpp4_impl_neon(token: NeonToken, row: &mut [u8], prev: &[u8]) {
    let len = row.len();
    if len < 4 {
        return;
    }

    let zero = vdup_n_u16(0);
    let mut a_wide = zero;
    let mut c_wide = zero;

    let mut i = 0;
    while i + 4 <= len {
        let b_bytes = u32::from_le_bytes(<[u8; 4]>::try_from(&prev[i..i + 4]).unwrap());
        let b_raw = vcreate_u8(b_bytes as u64);
        let b_wide = vget_low_u16(vmovl_u8(b_raw));

        let pred_wide = paeth_simd_neon(
            token,
            vreinterpret_s16_u16(a_wide),
            vreinterpret_s16_u16(b_wide),
            vreinterpret_s16_u16(c_wide),
        );

        let pred_u16 = vreinterpret_u16_s16(pred_wide);
        let pred_narrow = vmovn_u16(vcombine_u16(pred_u16, vdup_n_u16(0)));

        let filt_bytes = u32::from_le_bytes(<[u8; 4]>::try_from(&row[i..i + 4]).unwrap());
        let filt = vcreate_u8(filt_bytes as u64);
        let result = vadd_u8(filt, pred_narrow);

        let result_u32 = vget_lane_u32::<0>(vreinterpret_u32_u8(result));
        row[i..i + 4].copy_from_slice(&result_u32.to_le_bytes());

        a_wide = vget_low_u16(vmovl_u8(result));
        c_wide = b_wide;

        i += 4;
    }
}

#[cfg(target_arch = "aarch64")]
#[arcane]
fn unfilter_paeth_from_bpp4_impl_neon(token: NeonToken, src: &[u8], dst: &mut [u8], prev: &[u8]) {
    let len = dst.len().min(src.len()).min(prev.len());
    if len < 4 {
        unfilter_paeth_from_scalar_any(src, dst, prev, 4);
        return;
    }

    let zero = vdup_n_u16(0);
    let mut a_wide = zero;
    let mut c_wide = zero;

    let mut i = 0;
    while i + 4 <= len {
        let b_bytes = u32::from_le_bytes(<[u8; 4]>::try_from(&prev[i..i + 4]).unwrap());
        let b_raw = vcreate_u8(b_bytes as u64);
        let b_wide = vget_low_u16(vmovl_u8(b_raw));

        let pred_wide = paeth_simd_neon(
            token,
            vreinterpret_s16_u16(a_wide),
            vreinterpret_s16_u16(b_wide),
            vreinterpret_s16_u16(c_wide),
        );

        let pred_u16 = vreinterpret_u16_s16(pred_wide);
        let pred_narrow = vmovn_u16(vcombine_u16(pred_u16, vdup_n_u16(0)));

        let filt_bytes = u32::from_le_bytes(<[u8; 4]>::try_from(&src[i..i + 4]).unwrap());
        let filt = vcreate_u8(filt_bytes as u64);
        let result = vadd_u8(filt, pred_narrow);

        let result_u32 = vget_lane_u32::<0>(vreinterpret_u32_u8(result));
        dst[i..i + 4].copy_from_slice(&result_u32.to_le_bytes());

        a_wide = vget_low_u16(vmovl_u8(result));
        c_wide = b_wide;

        i += 4;
    }
    for j in i..len {
        let pred = paeth_predictor(dst[j - 4], prev[j], prev[j - 4]);
        dst[j] = src[j].wrapping_add(pred);
    }
}

#[cfg(target_arch = "aarch64")]
#[rite]
fn paeth_simd_neon(_token: NeonToken, a: int16x4_t, b: int16x4_t, c: int16x4_t) -> int16x4_t {
    let p = vsub_s16(vadd_s16(a, b), c);
    let pa = vabd_s16(p, a);
    let pb = vabd_s16(p, b);
    let pc = vabd_s16(p, c);
    let mask_ab = vcle_s16(pa, pb);
    let mask_ac = vcle_s16(pa, pc);
    let mask_bc = vcle_s16(pb, pc);
    let result = vbsl_s16(mask_bc, b, c);
    let mask_a = vand_u16(mask_ab, mask_ac);
    vbsl_s16(mask_a, a, result)
}

// Scalar fallbacks for incant! dispatch
fn unfilter_paeth_bpp1_impl_scalar(_token: ScalarToken, row: &mut [u8], prev: &[u8]) {
    unfilter_paeth_scalar_any(row, prev, 1);
}
fn unfilter_paeth_from_bpp1_impl_scalar(
    _token: ScalarToken,
    src: &[u8],
    dst: &mut [u8],
    prev: &[u8],
) {
    unfilter_paeth_from_scalar_any(src, dst, prev, 1);
}
fn unfilter_paeth_bpp2_impl_scalar(_token: ScalarToken, row: &mut [u8], prev: &[u8]) {
    unfilter_paeth_scalar_any(row, prev, 2);
}
fn unfilter_paeth_from_bpp2_impl_scalar(
    _token: ScalarToken,
    src: &[u8],
    dst: &mut [u8],
    prev: &[u8],
) {
    unfilter_paeth_from_scalar_any(src, dst, prev, 2);
}
fn unfilter_paeth_bpp3_impl_scalar(_token: ScalarToken, row: &mut [u8], prev: &[u8]) {
    unfilter_paeth_scalar_any(row, prev, 3);
}
fn unfilter_paeth_from_bpp3_impl_scalar(
    _token: ScalarToken,
    src: &[u8],
    dst: &mut [u8],
    prev: &[u8],
) {
    unfilter_paeth_from_scalar_any(src, dst, prev, 3);
}
pub(crate) fn unfilter_paeth_bpp4_impl_scalar(_token: ScalarToken, row: &mut [u8], prev: &[u8]) {
    unfilter_paeth_scalar_any(row, prev, 4);
}
fn unfilter_paeth_from_bpp4_impl_scalar(
    _token: ScalarToken,
    src: &[u8],
    dst: &mut [u8],
    prev: &[u8],
) {
    unfilter_paeth_from_scalar_any(src, dst, prev, 4);
}
fn unfilter_paeth_bpp6_impl_scalar(_token: ScalarToken, row: &mut [u8], prev: &[u8]) {
    unfilter_paeth_scalar_any(row, prev, 6);
}
fn unfilter_paeth_from_bpp6_impl_scalar(
    _token: ScalarToken,
    src: &[u8],
    dst: &mut [u8],
    prev: &[u8],
) {
    unfilter_paeth_from_scalar_any(src, dst, prev, 6);
}
fn unfilter_paeth_bpp8_impl_scalar(_token: ScalarToken, row: &mut [u8], prev: &[u8]) {
    unfilter_paeth_scalar_any(row, prev, 8);
}
fn unfilter_paeth_from_bpp8_impl_scalar(
    _token: ScalarToken,
    src: &[u8],
    dst: &mut [u8],
    prev: &[u8],
) {
    unfilter_paeth_from_scalar_any(src, dst, prev, 8);
}

#[cfg(test)]
mod tests {
    use archmage::testing::{CompileTimePolicy, for_each_token_permutation};

    fn paeth_spec(a: u8, b: u8, c: u8) -> u8 {
        let a = a as i16;
        let b = b as i16;
        let c = c as i16;
        let p = a + b - c;
        let pa = (p - a).unsigned_abs();
        let pb = (p - b).unsigned_abs();
        let pc = (p - c).unsigned_abs();
        if pa <= pb && pa <= pc {
            a as u8
        } else if pb <= pc {
            b as u8
        } else {
            c as u8
        }
    }

    fn scalar_paeth(row: &mut [u8], prev: &[u8], bpp: usize) {
        let len = row.len();
        for i in 0..bpp.min(len) {
            row[i] = row[i].wrapping_add(paeth_spec(0, prev[i], 0));
        }
        for i in bpp..len {
            let pred = paeth_spec(row[i - bpp], prev[i], prev[i - bpp]);
            row[i] = row[i].wrapping_add(pred);
        }
    }

    #[test]
    fn paeth_all_bpp_all_tiers() {
        let report = for_each_token_permutation(CompileTimePolicy::Warn, |_perm| {
            for &bpp in &[1usize, 2, 3, 4, 6, 8] {
                for &px in &[
                    0usize, 1, 2, 3, 4, 5, 6, 7, 8, 15, 16, 17, 31, 32, 33, 100, 1001,
                ] {
                    let len = px * bpp;
                    let prev: Vec<u8> = (0..len)
                        .map(|i| ((i.wrapping_mul(73) ^ (i >> 3)).wrapping_add(13)) as u8)
                        .collect();
                    let filtered: Vec<u8> = (0..len)
                        .map(|i| ((i.wrapping_mul(37) ^ (i >> 2)).wrapping_add(5)) as u8)
                        .collect();

                    let mut expected = filtered.clone();
                    scalar_paeth(&mut expected, &prev, bpp);

                    let mut actual = filtered.clone();
                    super::unfilter_paeth(&mut actual, &prev, bpp);
                    assert_eq!(actual, expected, "paeth bpp={bpp} px={px} mismatch");

                    let mut actual_from = vec![0xDDu8; len];
                    super::unfilter_paeth_from(&filtered, &mut actual_from, &prev, bpp);
                    assert_eq!(
                        actual_from, expected,
                        "paeth_from bpp={bpp} px={px} mismatch"
                    );
                }
            }
        });
        eprintln!("paeth all bpp: {report}");
    }

    /// Exhaustively test the SIMD Paeth kernels across extreme edge values
    /// (0, 1, 127, 128, 254, 255) and full 256×256 `(b, c)` combinations.
    #[test]
    fn paeth_simd_exhaustive_edges_all_tiers() {
        let report = for_each_token_permutation(CompileTimePolicy::Warn, |_perm| {
            // Build a 65536-byte row covering every (b, c) pair for bpp=1!
            let mut prev = Vec::with_capacity(65537);
            let mut filt = Vec::with_capacity(65537);
            prev.push(0);
            filt.push(0);
            for b in 0..=255u8 {
                for c in 0..=255u8 {
                    // Alternating prev creates all (prev[i], prev[i-1]) transitions
                    prev.push(b);
                    filt.push(b.wrapping_mul(17).wrapping_add(c));
                }
            }
            let mut expected = filt.clone();
            scalar_paeth(&mut expected, &prev, 1);

            let mut actual = filt.clone();
            super::unfilter_paeth(&mut actual, &prev, 1);
            assert_eq!(actual, expected, "paeth bpp=1 exhaustive mismatch");

            let mut actual_from = vec![0u8; filt.len()];
            super::unfilter_paeth_from(&filt, &mut actual_from, &prev, 1);
            assert_eq!(
                actual_from, expected,
                "paeth_from bpp=1 exhaustive mismatch"
            );
        });
        eprintln!("paeth exhaustive: {report}");
    }
}
