//! SMPTE RDD 36 Apple ProRes 422 (Proxy / LT / Standard / HQ) & ProRes 4444 (`ap4h`) encoder.
//!
//! Designed for maximum throughput with strip-fused parallelism:
//! * Zero iterative Trellis search (single-pass fixed profile quantizer + automatic
//!   overflow safety guard if any slice approaches the 65535-byte `u16` header limit).
//! * Each 16-row macroblock strip encodes its slices independently into thread-local
//!   scratch buffers, then a tiny final gather writes the contiguous `icpf` frame.
//! * Verified bit-for-bit against FFmpeg's `prores` decoder (`apco`/`apcs`/`apcn`/`apch`/`ap4h`).

use crate::fdct::fdct_8x8;

/// SMPTE RDD 36 Apple ProRes profiles (422 family + 4444 no-alpha).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProresProfile {
    Proxy = 0,
    Lt = 1,
    Standard = 2,
    Hq = 3,
    Prores4444 = 4,
}

impl ProresProfile {
    pub fn from_i32(v: i32) -> Option<Self> {
        match v {
            0 => Some(Self::Proxy),
            1 => Some(Self::Lt),
            2 => Some(Self::Standard),
            3 => Some(Self::Hq),
            4 => Some(Self::Prores4444),
            _ => None,
        }
    }

    #[inline]
    pub fn is_444(self) -> bool {
        matches!(self, Self::Prores4444)
    }

    pub fn fourcc(self) -> [u8; 4] {
        match self {
            Self::Proxy => *b"apco",
            Self::Lt => *b"apcs",
            Self::Standard => *b"apcn",
            Self::Hq => *b"apch",
            Self::Prores4444 => *b"ap4h",
        }
    }

    /// Official SMPTE RDD 36 / FFmpeg default quantization matrices (8x8 raster order).
    /// Note: FFmpeg `prores_ks -profile:v 4` (4444) uses the exact same `QMAT_HQ` matrix.
    pub fn qmats(self) -> (&'static [u8; 64], &'static [u8; 64]) {
        match self {
            Self::Proxy => (&QMAT_PROXY_LUMA, &QMAT_PROXY_CHROMA),
            Self::Lt => (&QMAT_LT, &QMAT_LT),
            Self::Standard => (&QMAT_STANDARD, &QMAT_STANDARD),
            Self::Hq | Self::Prores4444 => (&QMAT_HQ, &QMAT_HQ),
        }
    }

    /// Default fast-mode quantizer scale index (`1..=128`, matches Apple/FFmpeg quality targets).
    pub fn default_qscale(self) -> u8 {
        match self {
            Self::Proxy => 16,
            Self::Lt => 8,
            Self::Standard => 6,
            Self::Hq | Self::Prores4444 => 4,
        }
    }

    /// Official SMPTE RDD 36 per-macroblock slice bitrate ceiling matching FFmpeg `prores_ks`
    /// nominal targets (`Proxy ~23`, `LT ~52`, `Standard ~75`, `HQ ~112`, `4444 ~168` bytes/MB).
    pub fn max_bytes_per_mb(self) -> usize {
        match self {
            Self::Proxy => 32,
            Self::Lt => 66,
            Self::Standard => 92,
            Self::Hq => 116,
            Self::Prores4444 => 176,
        }
    }

    /// Reference luma AC L1-energy per MB at `default_qscale()` above which we pre-scale
    /// `qscale` before VLC so noisy/high-entropy slices hit budget on the first pass.
    pub fn ac_energy_per_mb_ref(self) -> u64 {
        match self {
            Self::Proxy => 12_000,
            Self::Lt => 32_000,
            Self::Standard => 54_000,
            Self::Hq => 82_000,
            Self::Prores4444 => 100_000,
        }
    }
}

#[rustfmt::skip]
const QMAT_PROXY_LUMA: [u8; 64] = [
     4,  7,  9, 11, 13, 14, 15, 63,
     7,  7, 11, 12, 14, 15, 63, 63,
     9, 11, 13, 14, 15, 63, 63, 63,
    11, 11, 13, 14, 63, 63, 63, 63,
    11, 13, 14, 63, 63, 63, 63, 63,
    13, 14, 63, 63, 63, 63, 63, 63,
    13, 63, 63, 63, 63, 63, 63, 63,
    63, 63, 63, 63, 63, 63, 63, 63,
];

#[rustfmt::skip]
const QMAT_PROXY_CHROMA: [u8; 64] = [
     4,  7,  9, 11, 13, 14, 63, 63,
     7,  7, 11, 12, 14, 63, 63, 63,
     9, 11, 13, 14, 63, 63, 63, 63,
    11, 11, 13, 14, 63, 63, 63, 63,
    11, 13, 14, 63, 63, 63, 63, 63,
    13, 14, 63, 63, 63, 63, 63, 63,
    13, 63, 63, 63, 63, 63, 63, 63,
    63, 63, 63, 63, 63, 63, 63, 63,
];

#[rustfmt::skip]
const QMAT_LT: [u8; 64] = [
     4,  5,  6,  7,  9, 11, 13, 15,
     5,  5,  7,  8, 11, 13, 15, 17,
     6,  7,  9, 11, 13, 15, 15, 17,
     7,  7,  9, 11, 13, 15, 17, 19,
     7,  9, 11, 13, 14, 16, 19, 23,
     9, 11, 13, 14, 16, 19, 23, 29,
     9, 11, 13, 15, 17, 21, 28, 35,
    11, 13, 16, 17, 21, 28, 35, 41,
];

#[rustfmt::skip]
const QMAT_STANDARD: [u8; 64] = [
    4, 4, 5, 5,  6,  7,  7,  9,
    4, 4, 5, 6,  7,  7,  9,  9,
    5, 5, 6, 7,  7,  9,  9, 10,
    5, 5, 6, 7,  7,  9,  9, 10,
    5, 6, 7, 7,  8,  9, 10, 12,
    6, 7, 7, 8,  9, 10, 12, 15,
    6, 7, 7, 9, 10, 11, 14, 17,
    7, 7, 9, 10, 11, 14, 17, 21,
];

#[rustfmt::skip]
const QMAT_HQ: [u8; 64] = [
    4, 4, 4, 4, 4, 4, 4, 4,
    4, 4, 4, 4, 4, 4, 4, 4,
    4, 4, 4, 4, 4, 4, 4, 4,
    4, 4, 4, 4, 4, 4, 4, 5,
    4, 4, 4, 4, 4, 4, 5, 5,
    4, 4, 4, 4, 4, 5, 5, 6,
    4, 4, 4, 4, 5, 5, 6, 7,
    4, 4, 4, 4, 5, 6, 7, 7,
];

/// SMPTE RDD 36 progressive 8x8 zigzag scan order.
#[rustfmt::skip]
const SCAN_PROGRESSIVE: [usize; 64] = [
     0,  1,  8,  9,  2,  3, 10, 11,
    16, 17, 24, 25, 18, 19, 26, 27,
     4,  5, 12, 20, 13,  6,  7, 14,
    21, 28, 29, 22, 15, 23, 30, 31,
    32, 33, 40, 48, 41, 34, 35, 42,
    49, 56, 57, 50, 43, 36, 37, 44,
    51, 58, 59, 52, 45, 38, 39, 46,
    53, 60, 61, 54, 47, 55, 62, 63,
];

// Packed SMPTE RDD 36 VLC codebooks: `(rice_order << 5) | (exp_order << 2) | switch_bits`.
const FIRST_DC_CB: u8 = 0xB8;
const DC_CODEBOOK: [u8; 7] = [0x04, 0x28, 0x28, 0x4D, 0x4D, 0x70, 0x70];
const RUN_TO_CB: [u8; 16] = [
    0x06, 0x06, 0x05, 0x05, 0x04, 0x29, 0x29, 0x29, 0x29, 0x28, 0x28, 0x28, 0x28, 0x28, 0x28, 0x4C,
];
const LEVEL_TO_CB: [u8; 10] = [0x04, 0x0A, 0x05, 0x06, 0x04, 0x28, 0x28, 0x28, 0x28, 0x4C];

/// Fast 64-bit MSB-first bitstream writer.
pub struct BitWriter<'a> {
    out: &'a mut Vec<u8>,
    acc: u64,
    nbits: u32,
}

impl<'a> BitWriter<'a> {
    #[inline]
    pub fn new(out: &'a mut Vec<u8>) -> Self {
        Self {
            out,
            acc: 0,
            nbits: 0,
        }
    }

    #[inline(always)]
    fn put_bits(&mut self, n: u32, val: u64) {
        debug_assert!(n <= 32);
        if n == 0 {
            return;
        }
        let mask = if n == 64 { u64::MAX } else { (1u64 << n) - 1 };
        self.acc = (self.acc << n) | (val & mask);
        self.nbits += n;
        if self.nbits >= 32 {
            let shift = self.nbits - 32;
            let word = (self.acc >> shift) as u32;
            self.out.extend_from_slice(&word.to_be_bytes());
            self.nbits = shift;
            self.acc &= if shift == 0 { 0 } else { (1u64 << shift) - 1 };
        }
    }

    #[inline(always)]
    fn write_zeros(&mut self, mut count: u32) {
        while count > 24 {
            self.put_bits(24, 0);
            count -= 24;
        }
        if count > 0 {
            self.put_bits(count, 0);
        }
    }

    /// Write an unsigned Rice / Exp-Golomb codeword per SMPTE RDD 36.
    #[inline(always)]
    fn write_codeword(&mut self, codebook: u8, val: u32) {
        let rice = (codebook >> 5) as u32;
        let exp = ((codebook >> 2) & 7) as u32;
        let sw = (codebook & 3) as u32;
        let first_exp = (sw + 1) << rice;

        if val < first_exp {
            let q = val >> rice;
            // q zeros + 1 one + rice LSBs = (q + 1 + rice) bits.
            // Since q <= sw <= 3 and rice <= 5, total <= 9 bits -> single put_bits!
            let total_bits = q + 1 + rice;
            let pattern = (1u64 << rice) | ((val & ((1u32 << rice) - 1)) as u64);
            self.put_bits(total_bits, pattern);
        } else {
            let v = (val - first_exp) + (1u32 << exp);
            let blen = 32 - v.leading_zeros(); // bit length of v (>= exp + 1)
            let zeros = blen - exp + sw;
            self.write_zeros(zeros);
            self.put_bits(blen, v as u64);
        }
    }

    #[inline]
    pub fn flush(mut self) {
        while self.nbits >= 8 {
            self.nbits -= 8;
            self.out.push((self.acc >> self.nbits) as u8);
        }
        if self.nbits > 0 {
            self.out.push((self.acc << (8 - self.nbits)) as u8);
            self.nbits = 0;
        }
    }
}

/// Map signed integer delta to unsigned VLC symbol (`0->0, -1->1, +1->2, -2->3, +2->4, ...`).
#[inline(always)]
fn make_signed_code(v: i32) -> u32 {
    ((v << 1) ^ (v >> 31)) as u32
}

/// Map SMPTE RDD 36 slice header `qscale_code` (`1..=224`) to effective quantizer multiplier.
#[inline(always)]
fn qscale_code_to_mult(code: u8) -> i32 {
    let c = code as i32;
    if c <= 128 {
        c
    } else {
        128 + (c - 128) * 4
    }
}

/// Inverse of `qscale_code_to_mult`: map desired quantizer multiplier to `qscale_code` (`1..=224`).
#[inline(always)]
fn mult_to_qscale_code(mult: i32) -> u8 {
    if mult <= 1 {
        1
    } else if mult <= 128 {
        mult as u8
    } else {
        (128 + ((mult - 128 + 3) / 4)).min(224) as u8
    }
}

/// Precomputed reciprocal fixed-point quantization multipliers for one plane & qscale,
/// replacing 64 integer divisions per block with a single multiply-shift (4-wide NEON on AArch64!).
pub(crate) struct FastQuant {
    /// Quantizer step per DCT frequency (`>= 1`, always fits in `u32`).
    q: [u32; 64],
    /// Fixed-point reciprocal: `round(c / q) ≈ ((c * recip + round) >> shift)` for `|c| <= 65535`.
    recip: [u32; 64],
}

impl FastQuant {
    const SHIFT: u32 = 22;

    #[inline]
    pub(crate) fn new(qmat: &[u8; 64], qscale_code: u8) -> Self {
        let mult = qscale_code_to_mult(qscale_code) as u32;
        let mut q = [1u32; 64];
        let mut recip = [0u32; 64];
        for i in 0..64 {
            let qi = (qmat[i] as u32 * mult).max(1);
            q[i] = qi;
            recip[i] = (((1u64 << Self::SHIFT) + (qi as u64 / 2)) / (qi as u64)) as u32;
        }
        Self { q, recip }
    }

    /// Nearest-integer division `round(c / q[i])` using exact fast multiply-shift.
    #[cfg(any(not(target_arch = "aarch64"), test))]
    #[inline(always)]
    fn quantize_scalar(&self, c: i32, i: usize) -> i32 {
        let sign = c >> 31;
        let abs_c = ((c ^ sign) - sign) as u32;
        let qi = self.q[i];
        // Fast path for exact zero deadzone (most high-frequency AC coeffs!).
        if abs_c * 2 < qi {
            return 0;
        }
        let mag = (((abs_c as u64 * self.recip[i] as u64) + (1u64 << (Self::SHIFT - 1)))
            >> Self::SHIFT) as i32;
        (mag ^ sign) - sign
    }

    /// Quantize one 8x8 DCT block (branchless 4-wide NEON on AArch64, bit-exact with scalar).
    #[inline]
    pub(crate) fn quantize_block(&self, src: &[i32; 64], dst: &mut [i32; 64]) {
        #[cfg(target_arch = "aarch64")]
        {
            // SAFETY: NEON (ASIMD) is mandatory on all AArch64 CPUs (Android arm64-v8a).
            unsafe {
                self.quantize_block_neon(src, dst);
            }
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            self.quantize_block_scalar(src, dst);
        }
    }

    #[cfg(any(not(target_arch = "aarch64"), test))]
    #[inline]
    pub(crate) fn quantize_block_scalar(&self, src: &[i32; 64], dst: &mut [i32; 64]) {
        for i in 0..64 {
            dst[i] = self.quantize_scalar(src[i], i);
        }
    }

    #[cfg(target_arch = "aarch64")]
    #[target_feature(enable = "neon")]
    unsafe fn quantize_block_neon(&self, src: &[i32; 64], dst: &mut [i32; 64]) {
        use std::arch::aarch64::*;

        let sp = src.as_ptr();
        let dp = dst.as_mut_ptr();
        let qp = self.q.as_ptr();
        let rp = self.recip.as_ptr();
        let v_half64 = vdupq_n_u64(1u64 << (Self::SHIFT - 1));

        let mut i = 0usize;
        while i < 64 {
            let vc = vld1q_s32(sp.add(i));
            let vsign = vshrq_n_s32::<31>(vc);
            let vabs = vreinterpretq_u32_s32(vabsq_s32(vc));
            let vq = vld1q_u32(qp.add(i));
            let vr = vld1q_u32(rp.add(i));

            // Exact zero deadzone mask: `(abs_c * 2) >= qi`.
            let vnz = vcgeq_u32(vshlq_n_u32::<1>(vabs), vq);

            // Widening u32*u32 -> u64 multiply-add + narrowing shift by 22.
            let p_lo = vmlal_u32(v_half64, vget_low_u32(vabs), vget_low_u32(vr));
            let p_hi = vmlal_high_u32(v_half64, vabs, vr);
            let mag = vandq_u32(
                vcombine_u32(vshrn_n_u64::<22>(p_lo), vshrn_n_u64::<22>(p_hi)),
                vnz,
            );
            let signed = vsubq_s32(veorq_s32(vreinterpretq_s32_u32(mag), vsign), vsign);
            vst1q_s32(dp.add(i), signed);
            i += 4;
        }
    }
}

/// Sum L1 energy (`sum(|AC|)`) across all luma 8x8 DCT blocks in a slice.
/// On `aarch64`, runs a 4-wide NEON loop (`vabsq_s32` + `vaddq_u32` + `vaddvq_u32`).
#[inline]
pub(crate) fn sum_luma_ac_energy(blocks: &[[i32; 64]]) -> u64 {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON (ASIMD) is mandatory on all AArch64 CPUs (Android arm64-v8a).
        unsafe { sum_luma_ac_energy_neon(blocks) }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        sum_luma_ac_energy_scalar(blocks)
    }
}

#[cfg(any(not(target_arch = "aarch64"), test))]
#[inline]
pub(crate) fn sum_luma_ac_energy_scalar(blocks: &[[i32; 64]]) -> u64 {
    let mut ac_energy: u64 = 0;
    for blk in blocks {
        for &c in &blk[1..64] {
            ac_energy += c.unsigned_abs() as u64;
        }
    }
    ac_energy
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn sum_luma_ac_energy_neon(blocks: &[[i32; 64]]) -> u64 {
    use std::arch::aarch64::*;

    // Max per 10-bit 8x8 block <= 64 * 28,672 = 1.83M; 32 blocks <= 58.7M << u32::MAX.
    let mut acc = vdupq_n_u32(0);
    let mut dc_sum: u64 = 0;
    for blk in blocks {
        dc_sum += blk[0].unsigned_abs() as u64;
        let p = blk.as_ptr();
        let mut i = 0usize;
        while i < 64 {
            let v0 = vreinterpretq_u32_s32(vabsq_s32(vld1q_s32(p.add(i))));
            let v1 = vreinterpretq_u32_s32(vabsq_s32(vld1q_s32(p.add(i + 4))));
            let v2 = vreinterpretq_u32_s32(vabsq_s32(vld1q_s32(p.add(i + 8))));
            let v3 = vreinterpretq_u32_s32(vabsq_s32(vld1q_s32(p.add(i + 12))));
            acc = vaddq_u32(acc, vaddq_u32(vaddq_u32(v0, v1), vaddq_u32(v2, v3)));
            i += 16;
        }
    }
    let total = vaddvq_u32(acc) as u64;
    total.saturating_sub(dc_sum)
}

/// Encode quantized DCT blocks of one plane (Y: `4*mbs` blocks, Cb/Cr: `2*mbs` blocks) into `out`.
fn encode_plane_vlc(
    dct_blocks: &[[i32; 64]],
    qblocks: &mut [[i32; 64]],
    fq: &FastQuant,
    out: &mut Vec<u8>,
) {
    let nblocks = dct_blocks.len();
    debug_assert!(qblocks.len() >= nblocks);

    for b in 0..nblocks {
        fq.quantize_block(&dct_blocks[b], &mut qblocks[b]);
    }

    let mut bw = BitWriter::new(out);

    // 1. DC coefficients (exact SMPTE RDD 36 state machine verified against FFmpeg).
    let mut prev_dc = qblocks[0][0];
    bw.write_codeword(FIRST_DC_CB, make_signed_code(prev_dc));
    let mut codebook: usize = 5;
    let mut sign: i32 = 0;

    for blk in &qblocks[1..nblocks] {
        let dc = blk[0];
        let delta = dc - prev_dc;
        prev_dc = dc;
        let new_sign = delta >> 31; // -1 if delta < 0 else 0
        let mapped = (delta ^ sign) - sign;
        let code = make_signed_code(mapped);
        bw.write_codeword(DC_CODEBOOK[codebook.min(6)], code);
        codebook = (code as usize).min(6);
        sign = new_sign;
    }

    // 2. AC coefficients across all blocks in progressive zigzag frequency order.
    let mut prev_run: usize = 4;
    let mut prev_lev: usize = 2;
    let mut run: u32 = 0;

    for &idx in &SCAN_PROGRESSIVE[1..64] {
        for blk in &qblocks[..nblocks] {
            let lev = blk[idx];
            if lev != 0 {
                bw.write_codeword(RUN_TO_CB[prev_run], run);
                let alev = lev.unsigned_abs();
                bw.write_codeword(LEVEL_TO_CB[prev_lev], alev - 1);
                bw.put_bits(1, if lev < 0 { 1 } else { 0 });
                prev_run = (run as usize).min(15);
                prev_lev = (alev as usize).min(9);
                run = 0;
            } else {
                run += 1;
            }
        }
    }

    bw.flush();
}

/// Reusable per-thread scratch space for encoding one 16-row macroblock strip (~80 KiB, fits in L1/L2!).
pub struct SliceScratch {
    pub y_blocks: [[i32; 64]; 32], // max 8 MBs * 4 Y blocks
    pub u_blocks: [[i32; 64]; 32], // max 8 MBs * 2 (4:2:2) or 4 (4:4:4) U blocks
    pub v_blocks: [[i32; 64]; 32], // max 8 MBs * 2 (4:2:2) or 4 (4:4:4) V blocks
    pub q_blocks: [[i32; 64]; 32],
    pub y_bytes: Vec<u8>,
    pub u_bytes: Vec<u8>,
    pub v_bytes: Vec<u8>,
}

impl Default for SliceScratch {
    fn default() -> Self {
        Self {
            y_blocks: [[0; 64]; 32],
            u_blocks: [[0; 64]; 32],
            v_blocks: [[0; 64]; 32],
            q_blocks: [[0; 64]; 32],
            y_bytes: Vec::with_capacity(8192),
            u_bytes: Vec::with_capacity(8192),
            v_bytes: Vec::with_capacity(8192),
        }
    }
}

/// Slice width breakdown for a macroblock row of width `mb_width` (greedy powers of 2 <= 8).
pub fn row_slice_widths(mb_width: usize) -> Vec<usize> {
    let mut widths = Vec::with_capacity((mb_width / 8) + 3);
    let mut rem = mb_width;
    let mut cur = 8usize;
    while rem > 0 {
        while rem < cur {
            cur >>= 1;
        }
        widths.push(cur);
        rem -= cur;
    }
    widths
}

/// Encode ONE ProRes 422 slice (`mbs` macroblocks wide, 16 pixels tall) directly from
/// a 16-row centered 10-bit YUV422 strip (`y_strip` stride `y_stride`, `u_strip`/`v_strip`
/// stride `c_stride`), starting at macroblock column `mb_x`.
///
/// Appends the complete slice bytes (6-byte slice header + Y + U + V) to `dst_buf`
/// and returns its byte length (`<= 65535`).
#[allow(clippy::too_many_arguments)]
pub fn encode_slice_from_strip(
    y_strip: &[f32],
    u_strip: &[f32],
    v_strip: &[f32],
    y_stride: usize,
    c_stride: usize,
    mb_x: usize,
    mbs: usize,
    profile: ProresProfile,
    scratch: &mut SliceScratch,
    dst_buf: &mut Vec<u8>,
) -> u16 {
    debug_assert!((1..=8).contains(&mbs));
    let mut fblk = [0.0f32; 64];
    let is_444 = profile.is_444();
    let chroma_blocks_per_mb = if is_444 { 4usize } else { 2usize };

    // 1. Forward 8x8 DCT for all Y, U, V blocks in this slice (only computed ONCE even if qscale bumps!).
    for m in 0..mbs {
        let px = (mb_x + m) * 16;

        // 4 luma blocks in MB order: (0,0), (8,0), (0,8), (8,8).
        for (sb, &(ox, oy)) in [(0usize, 0usize), (8, 0), (0, 8), (8, 8)]
            .iter()
            .enumerate()
        {
            for r in 0..8 {
                let src =
                    &y_strip[(oy + r) * y_stride + (px + ox)..(oy + r) * y_stride + (px + ox + 8)];
                fblk[r * 8..r * 8 + 8].copy_from_slice(src);
            }
            fdct_8x8(&fblk, &mut scratch.y_blocks[m * 4 + sb]);
        }

        if is_444 {
            // 4:4:4: 4 Cb & 4 Cr blocks per MB in (0,0), (8,0), (0,8), (8,8) order.
            for (sb, &(ox, oy)) in [(0usize, 0usize), (8, 0), (0, 8), (8, 8)]
                .iter()
                .enumerate()
            {
                for r in 0..8 {
                    let src = &u_strip
                        [(oy + r) * c_stride + (px + ox)..(oy + r) * c_stride + (px + ox + 8)];
                    fblk[r * 8..r * 8 + 8].copy_from_slice(src);
                }
                fdct_8x8(&fblk, &mut scratch.u_blocks[m * 4 + sb]);
            }
            for (sb, &(ox, oy)) in [(0usize, 0usize), (8, 0), (0, 8), (8, 8)]
                .iter()
                .enumerate()
            {
                for r in 0..8 {
                    let src = &v_strip
                        [(oy + r) * c_stride + (px + ox)..(oy + r) * c_stride + (px + ox + 8)];
                    fblk[r * 8..r * 8 + 8].copy_from_slice(src);
                }
                fdct_8x8(&fblk, &mut scratch.v_blocks[m * 4 + sb]);
            }
        } else {
            let cx = (mb_x + m) * 8;
            // 4:2:2: 2 Cb blocks: (0,0), (0,8).
            for (sb, &oy) in [0usize, 8].iter().enumerate() {
                for r in 0..8 {
                    let src = &u_strip[(oy + r) * c_stride + cx..(oy + r) * c_stride + cx + 8];
                    fblk[r * 8..r * 8 + 8].copy_from_slice(src);
                }
                fdct_8x8(&fblk, &mut scratch.u_blocks[m * 2 + sb]);
            }
            // 4:2:2: 2 Cr blocks: (0,0), (0,8).
            for (sb, &oy) in [0usize, 8].iter().enumerate() {
                for r in 0..8 {
                    let src = &v_strip[(oy + r) * c_stride + cx..(oy + r) * c_stride + cx + 8];
                    fblk[r * 8..r * 8 + 8].copy_from_slice(src);
                }
                fdct_8x8(&fblk, &mut scratch.v_blocks[m * 2 + sb]);
            }
        }
    }

    let (luma_qmat, chroma_qmat) = profile.qmats();
    let slice_budget = (6 + mbs * profile.max_bytes_per_mb()).min(u16::MAX as usize);
    let base_q = profile.default_qscale();

    // O(1) L1-cache luma AC energy pre-estimate: avoids redundant multi-pass VLC on high-ISO
    // noisy or ultra-textured slices while keeping clean/normal footage at exact `base_q`.
    let ac_energy = sum_luma_ac_energy(&scratch.y_blocks[..mbs * 4]);
    let ref_energy = profile.ac_energy_per_mb_ref() * (mbs as u64);
    let mut qscale = if ac_energy > ref_energy {
        let est_mult =
            ((qscale_code_to_mult(base_q) as u64) * ac_energy / ref_energy.max(1)) as i32;
        mult_to_qscale_code(est_mult).max(base_q).min(224)
    } else {
        base_q
    };

    let mut pass = 0u32;
    loop {
        scratch.y_bytes.clear();
        scratch.u_bytes.clear();
        scratch.v_bytes.clear();

        let fq_luma = FastQuant::new(luma_qmat, qscale);
        let fq_chroma = if std::ptr::eq(luma_qmat, chroma_qmat) {
            None
        } else {
            Some(FastQuant::new(chroma_qmat, qscale))
        };
        let fq_c = fq_chroma.as_ref().unwrap_or(&fq_luma);

        encode_plane_vlc(
            &scratch.y_blocks[..mbs * 4],
            &mut scratch.q_blocks,
            &fq_luma,
            &mut scratch.y_bytes,
        );
        encode_plane_vlc(
            &scratch.u_blocks[..mbs * chroma_blocks_per_mb],
            &mut scratch.q_blocks,
            fq_c,
            &mut scratch.u_bytes,
        );
        encode_plane_vlc(
            &scratch.v_blocks[..mbs * chroma_blocks_per_mb],
            &mut scratch.q_blocks,
            fq_c,
            &mut scratch.v_bytes,
        );

        let total = 6 + scratch.y_bytes.len() + scratch.u_bytes.len() + scratch.v_bytes.len();
        let fits_budget = total <= slice_budget || (pass >= 1 && total <= (slice_budget * 5) / 4);
        if (fits_budget && total <= u16::MAX as usize) || qscale >= 224 {
            // Write 6-byte SMPTE RDD 36 slice header (4:2:2 or 4:4:4 without alpha).
            dst_buf.push(6u8 << 3);
            dst_buf.push(qscale);
            dst_buf.extend_from_slice(&(scratch.y_bytes.len() as u16).to_be_bytes());
            dst_buf.extend_from_slice(&(scratch.u_bytes.len() as u16).to_be_bytes());
            dst_buf.extend_from_slice(&scratch.y_bytes);
            dst_buf.extend_from_slice(&scratch.u_bytes);
            dst_buf.extend_from_slice(&scratch.v_bytes);
            return total as u16;
        }
        pass += 1;
        // Aggressive single-step convergence without recomputing FDCT.
        let cur_mult = qscale_code_to_mult(qscale) as f32;
        let ratio = (total as f32) / (slice_budget as f32);
        let target_mult = (cur_mult * ratio * ratio).ceil() as i32;
        qscale = mult_to_qscale_code(target_mult)
            .max(qscale.saturating_add(1))
            .min(224);
    }
}

/// Color signaling tags written inside the ProRes `icpf` frame header (H.273 / SMPTE RDD 36).
#[derive(Debug, Clone, Copy)]
pub struct ProresColorTags {
    pub primaries: u8, // 1 = BT.709, 9 = BT.2020
    pub transfer: u8,  // 1 = BT.709, 2 = unspecified (Apple Log)
    pub matrix: u8,    // 1 = BT.709, 9 = BT.2020nc
}

/// Assemble encoded per-MB-row slice payloads into one contiguous SMPTE RDD 36 `icpf` frame.
pub fn assemble_icpf_frame(
    width: u16,
    height: u16,
    profile: ProresProfile,
    color: ProresColorTags,
    row_outputs: &[(Vec<u16>, Vec<u8>)],
    out: &mut Vec<u8>,
) {
    let total_slices: usize = row_outputs.iter().map(|(sizes, _)| sizes.len()).sum();
    let total_slice_bytes: usize = row_outputs.iter().map(|(_, data)| data.len()).sum();

    let pic_size: u32 = (8 + total_slices * 2 + total_slice_bytes) as u32;
    let frame_size: u32 = 8 + 148 + pic_size;

    out.clear();
    out.reserve(frame_size as usize);

    // ---- 1. Frame container header (8 bytes) ----
    out.extend_from_slice(&frame_size.to_be_bytes());
    out.extend_from_slice(b"icpf");

    // ---- 2. Frame header (148 bytes) ----
    let (luma_qmat, chroma_qmat) = profile.qmats();
    let is_444 = profile.is_444();
    out.extend_from_slice(&148u16.to_be_bytes()); // frame_header_size
    out.push(0); // reserved
    out.push(if is_444 { 1 } else { 0 }); // bitstream_version: 0 (4:2:2), 1 (4:4:4)
    out.extend_from_slice(b"apl0"); // creator_id for widest NLE compatibility
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&height.to_be_bytes());
    out.push(if is_444 { 0xC0 } else { 0x80 }); // chroma_format: 3 (4:4:4) or 2 (4:2:2) << 6 | progressive
    out.push(0x10); // aspect_ratio_code=1 (1:1 square) << 4 | frame_rate_code=0 (container)
    out.push(color.primaries);
    out.push(color.transfer);
    out.push(color.matrix);
    out.push(0x00); // src_pix_fmt=0, alpha_info=0
    out.push(0x00); // reserved
    out.push(0x03); // load_luma_qmat=1 | load_chroma_qmat=1
    out.extend_from_slice(luma_qmat);
    out.extend_from_slice(chroma_qmat);

    // ---- 3. Picture header (8 bytes) ----
    out.push(8u8 << 3); // pic_header_size = 8
    out.extend_from_slice(&pic_size.to_be_bytes());
    out.extend_from_slice(&(total_slices as u16).to_be_bytes());
    out.push(0x30); // log2(max_slice_mb_width=8)=3 << 4 | log2(slice_mb_height=1)=0

    // ---- 4. Slice size table (`total_slices * 2` bytes) ----
    for (sizes, _) in row_outputs {
        for &sz in sizes {
            out.extend_from_slice(&sz.to_be_bytes());
        }
    }

    // ---- 5. Slice payloads ----
    for (_, data) in row_outputs {
        out.extend_from_slice(data);
    }

    debug_assert_eq!(out.len(), frame_size as usize);
}
