//! Sub filter: `row[i] += row[i - bpp]`
//!
//! Sequential dependency across pixels, resolved in parallel per 128-bit chunk
//! via prefix sums (`log2(k)` shifts+adds) on x86_64 (`bpp = 1, 3, 4`) and
//! 2-pixel NEON batching (`bpp = 4`), with fused out-of-place `*_from` paths
//! that avoid an extra row copy before unfiltering.

use archmage::prelude::*;
#[cfg(target_arch = "aarch64")]
use safe_unaligned_simd::aarch64::{vld1_u8, vst1_u8};
#[cfg(target_arch = "wasm32")]
use safe_unaligned_simd::wasm32::v128_load32_zero;
#[cfg(target_arch = "x86_64")]
use safe_unaligned_simd::x86_64::{
    _mm_loadu_si32, _mm_loadu_si128, _mm_storeu_si32, _mm_storeu_si128,
};

pub(crate) fn unfilter_sub(row: &mut [u8], bpp: usize) {
    if row.len() <= bpp {
        return;
    }
    match bpp {
        1 => incant!(unfilter_sub_bpp1_impl(row), [v3, v2, scalar]),
        3 => incant!(unfilter_sub_bpp3_impl(row), [v3, v2, scalar]),
        4 => incant!(unfilter_sub_bpp4_impl(row), [v3, v1, neon, wasm128, scalar]),
        _ => unfilter_sub_scalar_any(row, bpp),
    }
}

/// Fused out-of-place Sub unfilter: `dst[i] = src[i] + dst[i - bpp]`.
pub(crate) fn unfilter_sub_from(src: &[u8], dst: &mut [u8], bpp: usize) {
    let len = dst.len().min(src.len());
    let src = &src[..len];
    let dst = &mut dst[..len];
    if len <= bpp {
        dst.copy_from_slice(src);
        return;
    }
    match bpp {
        1 => incant!(unfilter_sub_from_bpp1_impl(src, dst), [v3, v2, scalar]),
        3 => incant!(unfilter_sub_from_bpp3_impl(src, dst), [v3, v2, scalar]),
        4 => incant!(
            unfilter_sub_from_bpp4_impl(src, dst),
            [v3, v1, neon, wasm128, scalar]
        ),
        _ => unfilter_sub_from_scalar_any(src, dst, bpp),
    }
}

// ── Scalar implementations ───────────────────────────────────────────

fn unfilter_sub_scalar_any(row: &mut [u8], bpp: usize) {
    let len = row.len();
    if super::fixed::by_bpp!(bpp, len, sub(row)).is_some() {
        return;
    }
    for i in bpp..len {
        row[i] = row[i].wrapping_add(row[i - bpp]);
    }
}

fn unfilter_sub_from_scalar_any(src: &[u8], dst: &mut [u8], bpp: usize) {
    let len = dst.len().min(src.len());
    if super::fixed::by_bpp!(bpp, len, sub_from(src, dst)).is_some() {
        return;
    }
    let first = bpp.min(len);
    dst[..first].copy_from_slice(&src[..first]);
    for i in first..len {
        dst[i] = src[i].wrapping_add(dst[i - bpp]);
    }
}

// ── x86_64 prefix-sum helpers (SSSE3/V2 & AVX2/V3) ───────────────────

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

#[cfg(target_arch = "x86_64")]
#[rite]
fn prefix_sub_bpp3_step(
    _token: X64V2Token,
    v: __m128i,
    a_rep: __m128i,
    shuf_p3: __m128i,
) -> (__m128i, __m128i) {
    let v1 = _mm_add_epi8(v, _mm_slli_si128::<3>(v));
    let v2 = _mm_add_epi8(v1, _mm_slli_si128::<6>(v1));
    let out = _mm_add_epi8(v2, a_rep);
    let next_a = _mm_shuffle_epi8(out, shuf_p3);
    (out, next_a)
}

#[cfg(target_arch = "x86_64")]
#[rite]
fn prefix_sub_bpp1_step(
    _token: X64V2Token,
    v: __m128i,
    a_rep: __m128i,
    shuf_last: __m128i,
) -> (__m128i, __m128i) {
    let v1 = _mm_add_epi8(v, _mm_slli_si128::<1>(v));
    let v2 = _mm_add_epi8(v1, _mm_slli_si128::<2>(v1));
    let v3 = _mm_add_epi8(v2, _mm_slli_si128::<4>(v2));
    let v4 = _mm_add_epi8(v3, _mm_slli_si128::<8>(v3));
    let out = _mm_add_epi8(v4, a_rep);
    let next_a = _mm_shuffle_epi8(out, shuf_last);
    (out, next_a)
}

#[cfg(target_arch = "x86_64")]
#[rite]
fn prefix_sub_bpp4_step(_token: X64V1Token, v: __m128i, a_rep: __m128i) -> (__m128i, __m128i) {
    let v1 = _mm_add_epi8(v, _mm_slli_si128::<4>(v));
    let v2 = _mm_add_epi8(v1, _mm_slli_si128::<8>(v1));
    let out = _mm_add_epi8(v2, a_rep);
    let next_a = _mm_shuffle_epi32::<0xFF>(out);
    (out, next_a)
}

// ── x86_64 bpp=1 (V3 / V2) ───────────────────────────────────────────

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_sub_bpp1_impl_v3(token: Desktop64, row: &mut [u8]) {
    unfilter_sub_bpp1_body(token.v2(), row);
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_sub_bpp1_impl_v2(token: X64V2Token, row: &mut [u8]) {
    unfilter_sub_bpp1_body(token, row);
}

#[cfg(target_arch = "x86_64")]
#[rite]
fn unfilter_sub_bpp1_body(token: X64V2Token, row: &mut [u8]) {
    let len = row.len();
    let shuf_last = _mm_set1_epi8(15);
    let mut a_rep = _mm_setzero_si128();
    let mut i = 0;
    while i + 16 <= len {
        let v = _mm_loadu_si128(<&[u8; 16]>::try_from(&row[i..i + 16]).unwrap());
        let (out, next_a) = prefix_sub_bpp1_step(token, v, a_rep, shuf_last);
        _mm_storeu_si128(<&mut [u8; 16]>::try_from(&mut row[i..i + 16]).unwrap(), out);
        a_rep = next_a;
        i += 16;
    }
    let start = i.max(1);
    for j in start..len {
        row[j] = row[j].wrapping_add(row[j - 1]);
    }
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_sub_from_bpp1_impl_v3(token: Desktop64, src: &[u8], dst: &mut [u8]) {
    unfilter_sub_from_bpp1_body(token.v2(), src, dst);
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_sub_from_bpp1_impl_v2(token: X64V2Token, src: &[u8], dst: &mut [u8]) {
    unfilter_sub_from_bpp1_body(token, src, dst);
}

#[cfg(target_arch = "x86_64")]
#[rite]
fn unfilter_sub_from_bpp1_body(token: X64V2Token, src: &[u8], dst: &mut [u8]) {
    let len = dst.len().min(src.len());
    let shuf_last = _mm_set1_epi8(15);
    let mut a_rep = _mm_setzero_si128();
    let mut i = 0;
    while i + 16 <= len {
        let v = _mm_loadu_si128(<&[u8; 16]>::try_from(&src[i..i + 16]).unwrap());
        let (out, next_a) = prefix_sub_bpp1_step(token, v, a_rep, shuf_last);
        _mm_storeu_si128(<&mut [u8; 16]>::try_from(&mut dst[i..i + 16]).unwrap(), out);
        a_rep = next_a;
        i += 16;
    }
    if i == 0 && len > 0 {
        dst[0] = src[0];
        i = 1;
    }
    for j in i..len {
        dst[j] = src[j].wrapping_add(dst[j - 1]);
    }
}

// ── x86_64 bpp=3 (V3 / V2) ───────────────────────────────────────────

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_sub_bpp3_impl_v3(token: Desktop64, row: &mut [u8]) {
    unfilter_sub_bpp3_body(token.v2(), row);
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_sub_bpp3_impl_v2(token: X64V2Token, row: &mut [u8]) {
    unfilter_sub_bpp3_body(token, row);
}

#[cfg(target_arch = "x86_64")]
#[rite]
fn unfilter_sub_bpp3_body(token: X64V2Token, row: &mut [u8]) {
    let len = row.len();
    let shuf_p3 = _mm_setr_epi8(9, 10, 11, 9, 10, 11, 9, 10, 11, 9, 10, 11, -1, -1, -1, -1);
    let mut a_rep = _mm_setzero_si128();
    let mut i = 0;
    while i + 16 <= len {
        let v = _mm_loadu_si128(<&[u8; 16]>::try_from(&row[i..i + 16]).unwrap());
        let (out, next_a) = prefix_sub_bpp3_step(token, v, a_rep, shuf_p3);
        store12_sse2(token.v1(), &mut row[i..i + 12], out);
        a_rep = next_a;
        i += 12;
    }
    let start = i.max(3);
    for j in start..len {
        row[j] = row[j].wrapping_add(row[j - 3]);
    }
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_sub_from_bpp3_impl_v3(token: Desktop64, src: &[u8], dst: &mut [u8]) {
    unfilter_sub_from_bpp3_body(token.v2(), src, dst);
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_sub_from_bpp3_impl_v2(token: X64V2Token, src: &[u8], dst: &mut [u8]) {
    unfilter_sub_from_bpp3_body(token, src, dst);
}

#[cfg(target_arch = "x86_64")]
#[rite]
fn unfilter_sub_from_bpp3_body(token: X64V2Token, src: &[u8], dst: &mut [u8]) {
    let len = dst.len().min(src.len());
    let shuf_p3 = _mm_setr_epi8(9, 10, 11, 9, 10, 11, 9, 10, 11, 9, 10, 11, -1, -1, -1, -1);
    let mut a_rep = _mm_setzero_si128();
    let mut i = 0;
    while i + 16 <= len {
        let v = _mm_loadu_si128(<&[u8; 16]>::try_from(&src[i..i + 16]).unwrap());
        let (out, next_a) = prefix_sub_bpp3_step(token, v, a_rep, shuf_p3);
        _mm_storeu_si128(<&mut [u8; 16]>::try_from(&mut dst[i..i + 16]).unwrap(), out);
        a_rep = next_a;
        i += 12;
    }
    if i == 0 {
        let first = 3.min(len);
        dst[..first].copy_from_slice(&src[..first]);
        i = first;
    }
    for j in i..len {
        dst[j] = src[j].wrapping_add(dst[j - 3]);
    }
}

// ── x86_64 bpp=4 (V3 / V1) ───────────────────────────────────────────

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_sub_bpp4_impl_v3(token: Desktop64, row: &mut [u8]) {
    unfilter_sub_bpp4_body(token.v1(), row);
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_sub_bpp4_impl_v1(token: X64V1Token, row: &mut [u8]) {
    unfilter_sub_bpp4_body(token, row);
}

#[cfg(target_arch = "x86_64")]
#[rite]
fn unfilter_sub_bpp4_body(token: X64V1Token, row: &mut [u8]) {
    let len = row.len();
    let mut a_rep = _mm_setzero_si128();
    let mut i = 0;
    while i + 16 <= len {
        let v = _mm_loadu_si128(<&[u8; 16]>::try_from(&row[i..i + 16]).unwrap());
        let (out, next_a) = prefix_sub_bpp4_step(token, v, a_rep);
        _mm_storeu_si128(<&mut [u8; 16]>::try_from(&mut row[i..i + 16]).unwrap(), out);
        a_rep = next_a;
        i += 16;
    }
    let mut a = a_rep;
    if i == 0 && len >= 4 {
        a = _mm_loadu_si32(<&[u8; 4]>::try_from(&row[0..4]).unwrap());
        i = 4;
    }
    while i + 4 <= len {
        let filt = _mm_loadu_si32(<&[u8; 4]>::try_from(&row[i..i + 4]).unwrap());
        let result = _mm_add_epi8(filt, a);
        _mm_storeu_si32(
            <&mut [u8; 4]>::try_from(&mut row[i..i + 4]).unwrap(),
            result,
        );
        a = result;
        i += 4;
    }
    for j in i.max(4)..len {
        row[j] = row[j].wrapping_add(row[j - 4]);
    }
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_sub_from_bpp4_impl_v3(token: Desktop64, src: &[u8], dst: &mut [u8]) {
    unfilter_sub_from_bpp4_body(token.v1(), src, dst);
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn unfilter_sub_from_bpp4_impl_v1(token: X64V1Token, src: &[u8], dst: &mut [u8]) {
    unfilter_sub_from_bpp4_body(token, src, dst);
}

#[cfg(target_arch = "x86_64")]
#[rite]
fn unfilter_sub_from_bpp4_body(token: X64V1Token, src: &[u8], dst: &mut [u8]) {
    let len = dst.len().min(src.len());
    let mut a_rep = _mm_setzero_si128();
    let mut i = 0;
    while i + 16 <= len {
        let v = _mm_loadu_si128(<&[u8; 16]>::try_from(&src[i..i + 16]).unwrap());
        let (out, next_a) = prefix_sub_bpp4_step(token, v, a_rep);
        _mm_storeu_si128(<&mut [u8; 16]>::try_from(&mut dst[i..i + 16]).unwrap(), out);
        a_rep = next_a;
        i += 16;
    }
    if i == 0 {
        let first = 4.min(len);
        dst[..first].copy_from_slice(&src[..first]);
        i = first;
    }
    for j in i..len {
        dst[j] = src[j].wrapping_add(dst[j - 4]);
    }
}

// ── NEON bpp=4 (aarch64) ─────────────────────────────────────────────

#[cfg(target_arch = "aarch64")]
#[arcane]
pub(crate) fn unfilter_sub_bpp4_impl_neon(_token: NeonToken, row: &mut [u8]) {
    let len = row.len();
    if len < 8 {
        unfilter_sub_scalar_any(row, 4);
        return;
    }

    let first = u32::from_le_bytes(<[u8; 4]>::try_from(&row[0..4]).unwrap());
    let mut a = vreinterpret_u8_u32(vdup_n_u32(first));

    let mut i = 4;
    while i + 8 <= len {
        let v = vld1_u8(<&[u8; 8]>::try_from(&row[i..i + 8]).unwrap());
        let a_lo = vreinterpret_u8_u32(vset_lane_u32::<1>(0, vreinterpret_u32_u8(a)));
        let t = vadd_u8(v, a_lo);
        let zero = vdup_n_u8(0);
        let t_shifted = vext_u8::<4>(zero, t);
        let out = vadd_u8(t, t_shifted);
        vst1_u8(<&mut [u8; 8]>::try_from(&mut row[i..i + 8]).unwrap(), out);
        a = vext_u8::<4>(out, zero);
        i += 8;
    }

    while i < len {
        row[i] = row[i].wrapping_add(row[i - 4]);
        i += 1;
    }
}

#[cfg(target_arch = "aarch64")]
#[arcane]
fn unfilter_sub_from_bpp4_impl_neon(_token: NeonToken, src: &[u8], dst: &mut [u8]) {
    let len = dst.len().min(src.len());
    if len < 8 {
        unfilter_sub_from_scalar_any(src, dst, 4);
        return;
    }

    dst[0..4].copy_from_slice(&src[0..4]);
    let first = u32::from_le_bytes(<[u8; 4]>::try_from(&src[0..4]).unwrap());
    let mut a = vreinterpret_u8_u32(vdup_n_u32(first));

    let mut i = 4;
    while i + 8 <= len {
        let v = vld1_u8(<&[u8; 8]>::try_from(&src[i..i + 8]).unwrap());
        let a_lo = vreinterpret_u8_u32(vset_lane_u32::<1>(0, vreinterpret_u32_u8(a)));
        let t = vadd_u8(v, a_lo);
        let zero = vdup_n_u8(0);
        let t_shifted = vext_u8::<4>(zero, t);
        let out = vadd_u8(t, t_shifted);
        vst1_u8(<&mut [u8; 8]>::try_from(&mut dst[i..i + 8]).unwrap(), out);
        a = vext_u8::<4>(out, zero);
        i += 8;
    }

    while i < len {
        dst[i] = src[i].wrapping_add(dst[i - 4]);
        i += 1;
    }
}

// ── WASM SIMD128 bpp=4 ──────────────────────────────────────────────

#[cfg(target_arch = "wasm32")]
#[arcane]
fn unfilter_sub_bpp4_impl_wasm128(_token: Wasm128Token, row: &mut [u8]) {
    let len = row.len();
    if len < 8 {
        unfilter_sub_scalar_any(row, 4);
        return;
    }

    let mut a = v128_load32_zero(<&[u8; 4]>::try_from(&row[0..4]).unwrap());

    let mut i = 4;
    while i + 4 <= len {
        let filt = v128_load32_zero(<&[u8; 4]>::try_from(&row[i..i + 4]).unwrap());
        let result = i8x16_add(filt, a);
        let val = (i32x4_extract_lane::<0>(result) as u32).to_le_bytes();
        row[i..i + 4].copy_from_slice(&val);
        a = result;
        i += 4;
    }
}

#[cfg(target_arch = "wasm32")]
#[arcane]
fn unfilter_sub_from_bpp4_impl_wasm128(_token: Wasm128Token, src: &[u8], dst: &mut [u8]) {
    let len = dst.len().min(src.len());
    if len < 8 {
        unfilter_sub_from_scalar_any(src, dst, 4);
        return;
    }

    dst[0..4].copy_from_slice(&src[0..4]);
    let mut a = v128_load32_zero(<&[u8; 4]>::try_from(&src[0..4]).unwrap());

    let mut i = 4;
    while i + 4 <= len {
        let filt = v128_load32_zero(<&[u8; 4]>::try_from(&src[i..i + 4]).unwrap());
        let result = i8x16_add(filt, a);
        let val = (i32x4_extract_lane::<0>(result) as u32).to_le_bytes();
        dst[i..i + 4].copy_from_slice(&val);
        a = result;
        i += 4;
    }
}

// Scalar fallbacks for incant! dispatch
fn unfilter_sub_bpp1_impl_scalar(_token: ScalarToken, row: &mut [u8]) {
    unfilter_sub_scalar_any(row, 1);
}

fn unfilter_sub_from_bpp1_impl_scalar(_token: ScalarToken, src: &[u8], dst: &mut [u8]) {
    unfilter_sub_from_scalar_any(src, dst, 1);
}

fn unfilter_sub_bpp3_impl_scalar(_token: ScalarToken, row: &mut [u8]) {
    unfilter_sub_scalar_any(row, 3);
}

fn unfilter_sub_from_bpp3_impl_scalar(_token: ScalarToken, src: &[u8], dst: &mut [u8]) {
    unfilter_sub_from_scalar_any(src, dst, 3);
}

pub(crate) fn unfilter_sub_bpp4_impl_scalar(_token: ScalarToken, row: &mut [u8]) {
    unfilter_sub_scalar_any(row, 4);
}

fn unfilter_sub_from_bpp4_impl_scalar(_token: ScalarToken, src: &[u8], dst: &mut [u8]) {
    unfilter_sub_from_scalar_any(src, dst, 4);
}

#[cfg(test)]
mod tests {
    use archmage::testing::{CompileTimePolicy, for_each_token_permutation};

    fn scalar_sub(row: &mut [u8], bpp: usize) {
        let len = row.len();
        for i in bpp..len {
            row[i] = row[i].wrapping_add(row[i - bpp]);
        }
    }

    #[test]
    fn sub_bpp4_all_tiers() {
        let report = for_each_token_permutation(CompileTimePolicy::Warn, |_perm| {
            for &len in &[0, 4, 8, 12, 16, 20, 24, 28, 100, 4096, 65536] {
                let filtered: Vec<u8> = (0..len).map(|i| (i * 3 + 5) as u8).collect();

                let mut expected = filtered.clone();
                scalar_sub(&mut expected, 4);

                let mut actual = filtered.clone();
                super::unfilter_sub(&mut actual, 4);
                assert_eq!(actual, expected, "sub bpp=4 mismatch at len={len}");

                let mut actual_from = vec![0xCCu8; len];
                super::unfilter_sub_from(&filtered, &mut actual_from, 4);
                assert_eq!(
                    actual_from, expected,
                    "sub_from bpp=4 mismatch at len={len}"
                );
            }
        });
        eprintln!("sub bpp=4: {report}");
    }

    #[test]
    fn sub_bpp3_all_tiers() {
        let report = for_each_token_permutation(CompileTimePolicy::Warn, |_perm| {
            for &len in &[
                0, 3, 6, 9, 12, 15, 18, 21, 24, 27, 30, 99, 4095, 12000, 65535,
            ] {
                let filtered: Vec<u8> = (0..len).map(|i| (i * 3 + 5) as u8).collect();

                let mut expected = filtered.clone();
                scalar_sub(&mut expected, 3);

                let mut actual = filtered.clone();
                super::unfilter_sub(&mut actual, 3);
                assert_eq!(actual, expected, "sub bpp=3 mismatch at len={len}");

                let mut actual_from = vec![0xCCu8; len];
                super::unfilter_sub_from(&filtered, &mut actual_from, 3);
                assert_eq!(
                    actual_from, expected,
                    "sub_from bpp=3 mismatch at len={len}"
                );
            }
        });
        eprintln!("sub bpp=3: {report}");
    }

    #[test]
    fn sub_bpp1_all_tiers() {
        let report = for_each_token_permutation(CompileTimePolicy::Warn, |_perm| {
            for &len in &[0, 1, 2, 7, 15, 16, 17, 31, 32, 33, 100, 4000] {
                let filtered: Vec<u8> = (0..len).map(|i| (i * 7 + 3) as u8).collect();

                let mut expected = filtered.clone();
                scalar_sub(&mut expected, 1);

                let mut actual = filtered.clone();
                super::unfilter_sub(&mut actual, 1);
                assert_eq!(actual, expected, "sub bpp=1 mismatch at len={len}");

                let mut actual_from = vec![0xCCu8; len];
                super::unfilter_sub_from(&filtered, &mut actual_from, 1);
                assert_eq!(
                    actual_from, expected,
                    "sub_from bpp=1 mismatch at len={len}"
                );
            }
        });
        eprintln!("sub bpp=1: {report}");
    }

    #[test]
    fn sub_other_bpp_unchanged() {
        for &bpp in &[2, 6, 8] {
            for &len in &[0, bpp, bpp * 4, bpp * 100] {
                let filtered: Vec<u8> = (0..len).map(|i| (i * 5 + 7) as u8).collect();

                let mut expected = filtered.clone();
                scalar_sub(&mut expected, bpp);

                let mut actual = filtered.clone();
                super::unfilter_sub(&mut actual, bpp);
                assert_eq!(actual, expected, "sub bpp={bpp} mismatch at len={len}");

                let mut actual_from = vec![0xCCu8; len];
                super::unfilter_sub_from(&filtered, &mut actual_from, bpp);
                assert_eq!(
                    actual_from, expected,
                    "sub_from bpp={bpp} mismatch at len={len}"
                );
            }
        }
    }
}
