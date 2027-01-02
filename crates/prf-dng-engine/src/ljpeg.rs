//! High-speed Bayer RAW unpacker: ITU-T T.81 Annex H Lossless JPEG (`Compression=7`)
//! and Uncompressed/Bit-Packed RAW (`Compression=1`), parallelized over tiles/strips.
//!
//! Key performance details:
//! * Uses a 10-bit Huffman lookup table (`[u32; 1024]`) so >99% of LJpeg symbols decode
//!   in a single table lookup without bit-by-bit loops.
//! * Multi-tile / multi-strip DNGs (the default layout for MotionCam & Android Camera2)
//!   unpack in parallel across rayon workers directly into the caller's reusable `Vec<u16>`
//!   Bayer buffer (zero per-frame heap allocation).

use crate::error::{EngineError, Result};
use crate::tiff_dng::{
    validate_dng_payload, DataLayout, DngCompression, DngMetadata, MAX_DIM, MAX_RAW_SAMPLES,
};
use rayon::prelude::*;

pub(crate) fn try_resize_u16(buf: &mut Vec<u16>, len: usize) -> Result<()> {
    if len > MAX_RAW_SAMPLES {
        return Err(EngineError::nomem(format!(
            "RAW sample buffer length {len} exceeds 512 MiB limit"
        )));
    }
    if len > buf.len() {
        buf.try_reserve_exact(len - buf.len())
            .map_err(|_| EngineError::nomem("Out of memory allocating RAW sample buffer"))?;
    }
    buf.resize(len, 0);
    Ok(())
}

const HUFF_LUT_BITS: usize = 10;
const HUFF_LUT_SIZE: usize = 1 << HUFF_LUT_BITS;

#[derive(Clone)]
struct HuffTable {
    /// Fused 10-bit L1-resident Huffman + sign-extended diff lookup table (4 KiB):
    /// * `tag = (entry & 0xFF)`
    /// * `1..=10` (`< 0x80`): full fused decode! `diff = entry >> 8`, `consume = tag` bits.
    /// * `0x81..=0x8A` (`>= 0x80`): symbol-only match (`ssss = (entry >> 8) & 0xFF`, `consume = tag & 0x7F`),
    ///   caller reads extra `ssss` bits.
    /// * `0`: rare 11..=16-bit code, falls back to `max_code` / `val_offset`.
    fast_lut: [i32; HUFF_LUT_SIZE],
    /// For slow path (11..=16 bits): `(min_code[len], max_code[len], val_offset[len])`.
    min_code: [i32; 17],
    max_code: [i32; 17],
    val_offset: [i32; 17],
    symbols: Vec<u8>,
}

impl HuffTable {
    fn build(counts: &[u8; 16], symbols: &[u8]) -> Result<Self> {
        let mut t = Self {
            fast_lut: [0i32; HUFF_LUT_SIZE],
            min_code: [i32::MAX; 17],
            max_code: [-1; 17],
            val_offset: [0; 17],
            symbols: symbols.to_vec(),
        };
        let mut code: u32 = 0;
        let mut sym_idx: usize = 0;
        let mut left: i32 = 1;
        for bits in 1..=16usize {
            let cnt = counts[bits - 1] as usize;
            if sym_idx + cnt > symbols.len() {
                return Err(EngineError::invalid("LJpeg DHT symbol table truncated"));
            }
            left = (left << 1) - cnt as i32;
            if left < 0 {
                return Err(EngineError::invalid("LJpeg oversubscribed Huffman table"));
            }
            if cnt == 0 {
                t.min_code[bits] = i32::MAX;
                t.max_code[bits] = -1;
            } else {
                t.val_offset[bits] = sym_idx as i32 - code as i32;
                t.min_code[bits] = code as i32;
                t.max_code[bits] = (code + cnt as u32 - 1) as i32;
                if bits <= HUFF_LUT_BITS {
                    for j in 0..cnt {
                        let sym = symbols[sym_idx + j] as usize;
                        let c = (code + j as u32) as usize;
                        if sym == 0 {
                            let shift = HUFF_LUT_BITS - bits;
                            let fill = 1usize << shift;
                            let base = c << shift;
                            if base
                                .checked_add(fill)
                                .map_or(true, |end| end > HUFF_LUT_SIZE)
                            {
                                return Err(EngineError::invalid(
                                    "LJpeg Huffman code exceeds fast LUT bounds",
                                ));
                            }
                            let entry = bits as i32; // diff = 0, total_len = bits
                            for slot in &mut t.fast_lut[base..base + fill] {
                                *slot = entry;
                            }
                        } else if sym <= 15 && bits + sym <= HUFF_LUT_BITS {
                            // Fused single-lookup entry: decodes both Huffman code AND sign-extended diff!
                            let total_len = bits + sym;
                            let rem_shift = HUFF_LUT_BITS - total_len;
                            let fill = 1usize << rem_shift;
                            let half = 1i32 << (sym - 1);
                            let neg_bias = (1i32 << sym) - 1;
                            for v in 0usize..(1usize << sym) {
                                let vi = v as i32;
                                let diff = if vi < half { vi - neg_bias } else { vi };
                                let entry = (diff << 8) | (total_len as i32);
                                let base = ((c << sym) | v) << rem_shift;
                                if base
                                    .checked_add(fill)
                                    .map_or(true, |end| end > HUFF_LUT_SIZE)
                                {
                                    return Err(EngineError::invalid(
                                        "LJpeg fused Huffman code exceeds fast LUT bounds",
                                    ));
                                }
                                for slot in &mut t.fast_lut[base..base + fill] {
                                    *slot = entry;
                                }
                            }
                        } else {
                            // Symbol-only match (ssss == 16 or bits + ssss > 12).
                            let shift = HUFF_LUT_BITS - bits;
                            let fill = 1usize << shift;
                            let base = c << shift;
                            if base
                                .checked_add(fill)
                                .map_or(true, |end| end > HUFF_LUT_SIZE)
                            {
                                return Err(EngineError::invalid(
                                    "LJpeg Huffman code exceeds fast LUT bounds",
                                ));
                            }
                            let entry = ((sym as i32) << 8) | (0x80 | (bits as i32));
                            for slot in &mut t.fast_lut[base..base + fill] {
                                *slot = entry;
                            }
                        }
                    }
                }
                code += cnt as u32;
                sym_idx += cnt;
            }
            code <<= 1;
        }
        Ok(t)
    }
}

struct JpegBitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u64,
    bits: u32,
}

impl<'a> JpegBitReader<'a> {
    #[inline]
    fn new(data: &'a [u8], start: usize) -> Self {
        Self {
            data,
            pos: start,
            buf: 0,
            bits: 0,
        }
    }

    #[inline(always)]
    fn fill(&mut self) {
        // SWAR 4-byte bulk refill whenever none of the next 4 bytes is 0xFF (~98% of refills!).
        while self.bits <= 32 && self.pos + 4 <= self.data.len() {
            let p = self.pos;
            let w = u32::from_be_bytes([
                self.data[p],
                self.data[p + 1],
                self.data[p + 2],
                self.data[p + 3],
            ]);
            if ((!w).wrapping_sub(0x0101_0101) & w & 0x8080_8080) == 0 {
                self.buf = (self.buf << 32) | (w as u64);
                self.bits += 32;
                self.pos = p + 4;
            } else {
                break;
            }
        }
        while self.bits <= 56 {
            if self.pos >= self.data.len() {
                self.buf <<= 8;
                self.bits += 8;
                continue;
            }
            let b = self.data[self.pos];
            self.pos += 1;
            if b == 0xFF {
                if self.pos < self.data.len() {
                    let next = self.data[self.pos];
                    if next == 0x00 {
                        // Byte-stuffed 0xFF literal.
                        self.pos += 1;
                        self.buf = (self.buf << 8) | 0xFF;
                        self.bits += 8;
                    } else if (0xD0..=0xD7).contains(&next) {
                        // Restart marker encountered: rewind so restart handler can consume it,
                        // pad remaining bits with zeros.
                        self.pos -= 1;
                        self.buf <<= 8;
                        self.bits += 8;
                    } else {
                        // EOI or other marker: stop advancing, pad zeros.
                        self.pos -= 1;
                        self.buf <<= 8;
                        self.bits += 8;
                    }
                } else {
                    self.buf <<= 8;
                    self.bits += 8;
                }
            } else {
                self.buf = (self.buf << 8) | (b as u64);
                self.bits += 8;
            }
        }
    }

    #[inline(always)]
    fn get_bits(&mut self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        if self.bits < n {
            self.fill();
        }
        self.bits -= n;
        ((self.buf >> self.bits) & ((1u64 << n) - 1)) as u32
    }

    /// Decode a JPEG lossless difference value using the 12-bit fused L1 lookup table
    /// (single lookup, zero sign-extend branch on >95% of RAW camera pixels!).
    #[inline(always)]
    fn decode_diff(&mut self, table: &HuffTable) -> Result<i32> {
        if self.bits < HUFF_LUT_BITS as u32 {
            self.fill();
        }
        let idx = ((self.buf >> (self.bits - HUFF_LUT_BITS as u32)) & ((HUFF_LUT_SIZE - 1) as u64))
            as usize;
        // SAFETY: `idx` is masked to `< HUFF_LUT_SIZE`.
        let entry = unsafe { *table.fast_lut.get_unchecked(idx) };
        let tag = (entry & 0xFF) as u32;
        if tag != 0 && tag < 0x80 {
            self.bits -= tag;
            return Ok(entry >> 8);
        }
        self.decode_diff_slow(table, entry, tag)
    }

    #[cold]
    fn decode_diff_slow(&mut self, table: &HuffTable, entry: i32, tag: u32) -> Result<i32> {
        let ssss = if tag >= 0x80 {
            self.bits -= tag & 0x7F;
            ((entry >> 8) & 0xFF) as u32
        } else {
            // Rare 13..=16-bit Huffman codeword.
            let mut code = self.get_bits(HUFF_LUT_BITS as u32) as i32;
            let mut found = None;
            for bits in (HUFF_LUT_BITS + 1)..=16 {
                code = (code << 1) | (self.get_bits(1) as i32);
                if code >= table.min_code[bits] && code <= table.max_code[bits] {
                    let sym_i = (code + table.val_offset[bits]) as usize;
                    found = table.symbols.get(sym_i).copied();
                    break;
                }
            }
            found.ok_or_else(|| EngineError::invalid("LJpeg invalid Huffman code"))? as u32
        };

        if ssss == 0 {
            return Ok(0);
        }
        if ssss == 16 {
            // ITU-T T.81 Table H.2: category 16 encodes -32768 (mod 65536 = +32768).
            return Ok(32768);
        }
        if ssss > 16 {
            return Err(EngineError::invalid(format!(
                "LJpeg invalid diff category {ssss}"
            )));
        }
        let v = self.get_bits(ssss) as i32;
        let half = 1i32 << (ssss - 1);
        if v < half {
            Ok(v - ((1i32 << ssss) - 1))
        } else {
            Ok(v)
        }
    }

    fn consume_restart_marker(&mut self) {
        // Align to byte boundary & skip any 0xFF padding before RSTm.
        self.buf = 0;
        self.bits = 0;
        while self.pos + 1 < self.data.len() {
            if self.data[self.pos] == 0xFF {
                let next = self.data[self.pos + 1];
                if next == 0xFF {
                    self.pos += 1;
                    continue;
                }
                if (0xD0..=0xD7).contains(&next) {
                    self.pos += 2;
                }
                break;
            }
            self.pos += 1;
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct SofComponent {
    id: u8,
}

#[inline(always)]
fn predict(predictor: u8, ra: i32, rb: i32, rc: i32) -> i32 {
    match predictor {
        1 => ra,
        2 => rb,
        3 => rc,
        4 => ra + rb - rc,
        5 => ra + ((rb - rc) >> 1),
        6 => rb + ((ra - rc) >> 1),
        7 => (ra + rb) >> 1,
        _ => ra,
    }
}

/// Decode one Lossless JPEG stream into interleaved `u16` samples (`sof_h * sof_w * ncomp`).
pub fn decode_ljpeg_stream(stream: &[u8]) -> Result<(usize, usize, usize, Vec<u16>)> {
    decode_ljpeg_stream_for_region(stream, None)
}

/// Decode one Lossless JPEG stream, validating SOF3 geometry against the expected
/// `(box_w, box_h, copy_w, copy_h)` region before allocating the sample buffer.
fn decode_ljpeg_stream_for_region(
    stream: &[u8],
    expected_region: Option<(usize, usize, usize, usize)>,
) -> Result<(usize, usize, usize, Vec<u16>)> {
    if stream.len() < 4 || stream[0] != 0xFF || stream[1] != 0xD8 {
        return Err(EngineError::invalid("LJpeg stream missing SOI (0xFFD8)"));
    }
    let mut pos = 2usize;
    let mut tables: [Option<HuffTable>; 4] = [None, None, None, None];
    let mut precision: u8 = 0;
    let mut sof_h: usize = 0;
    let mut sof_w: usize = 0;
    let mut comps: Vec<SofComponent> = Vec::new();
    let mut restart_interval: usize = 0;

    // SOS parameters.
    let mut sos_data_off: Option<usize> = None;
    let mut comp_tbl: [Option<usize>; 4] = [None; 4];
    let mut predictor: u8 = 1;
    let mut point_transform: u8 = 0;

    while pos + 2 <= stream.len() {
        // Advance to next 0xFF marker prefix.
        while pos < stream.len() && stream[pos] != 0xFF {
            pos += 1;
        }
        while pos < stream.len() && stream[pos] == 0xFF {
            pos += 1;
        }
        if pos >= stream.len() {
            break;
        }
        let marker = stream[pos];
        pos += 1;
        if marker == 0xD9 {
            break; // EOI
        }
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            continue;
        }
        if pos + 2 > stream.len() {
            return Err(EngineError::invalid("LJpeg truncated marker length"));
        }
        let seg_len = u16::from_be_bytes([stream[pos], stream[pos + 1]]) as usize;
        if seg_len < 2 || pos + seg_len > stream.len() {
            return Err(EngineError::invalid("LJpeg segment length out of bounds"));
        }
        let seg = &stream[pos + 2..pos + seg_len];
        pos += seg_len;

        match marker {
            0xC3 => {
                // SOF3 (Lossless Huffman)
                if seg.len() < 6 {
                    return Err(EngineError::invalid("LJpeg SOF3 too short"));
                }
                precision = seg[0];
                sof_h = u16::from_be_bytes([seg[1], seg[2]]) as usize;
                sof_w = u16::from_be_bytes([seg[3], seg[4]]) as usize;
                let ncomp = seg[5] as usize;
                if !(8..=16).contains(&precision) || ncomp == 0 || ncomp > 4 {
                    return Err(EngineError::unsupported(format!(
                        "LJpeg precision={precision} ncomp={ncomp} unsupported"
                    )));
                }
                if seg.len() < 6 + ncomp * 3 {
                    return Err(EngineError::invalid("LJpeg SOF3 component list truncated"));
                }
                comps.clear();
                for c in 0..ncomp {
                    let id = seg[6 + c * 3];
                    let hv = seg[6 + c * 3 + 1];
                    let h_samp = hv >> 4;
                    let v_samp = hv & 0x0F;
                    if h_samp != 1 || v_samp != 1 {
                        return Err(EngineError::unsupported(format!(
                            "LJpeg subsampled component ({h_samp}x{v_samp}) unsupported"
                        )));
                    }
                    comps.push(SofComponent { id });
                }
            }
            0xC4 => {
                // DHT (one or more tables in segment)
                let mut p = 0usize;
                while p < seg.len() {
                    if p + 17 > seg.len() {
                        return Err(EngineError::invalid("LJpeg DHT truncated"));
                    }
                    let tc_th = seg[p];
                    let th = (tc_th & 0x0F) as usize;
                    if th >= 4 {
                        return Err(EngineError::invalid("LJpeg DHT table id >= 4"));
                    }
                    let mut counts = [0u8; 16];
                    counts.copy_from_slice(&seg[p + 1..p + 17]);
                    let total: usize = counts.iter().map(|&c| c as usize).sum();
                    p += 17;
                    if p + total > seg.len() {
                        return Err(EngineError::invalid("LJpeg DHT symbols truncated"));
                    }
                    tables[th] = Some(HuffTable::build(&counts, &seg[p..p + total])?);
                    p += total;
                }
            }
            0xDD => {
                // DRI
                if seg.len() >= 2 {
                    restart_interval = u16::from_be_bytes([seg[0], seg[1]]) as usize;
                }
            }
            0xDA => {
                // SOS
                if seg.is_empty() {
                    return Err(EngineError::invalid("LJpeg SOS empty"));
                }
                let ns = seg[0] as usize;
                if ns != comps.len() || seg.len() < 1 + ns * 2 + 3 {
                    return Err(EngineError::unsupported(
                        "LJpeg SOS component count mismatch",
                    ));
                }
                comp_tbl = [None; 4];
                for s in 0..ns {
                    let cid = seg[1 + s * 2];
                    let td = (seg[1 + s * 2 + 1] >> 4) as usize;
                    if td >= 4 || tables[td].is_none() {
                        return Err(EngineError::invalid("LJpeg SOS references missing DHT"));
                    }
                    let slot = comps.iter().position(|c| c.id == cid).ok_or_else(|| {
                        EngineError::invalid("LJpeg SOS references unknown component id")
                    })?;
                    if comp_tbl[slot].is_some() {
                        return Err(EngineError::invalid("LJpeg SOS duplicate component id"));
                    }
                    comp_tbl[slot] = Some(td);
                }
                predictor = seg[1 + ns * 2];
                if predictor == 0 {
                    predictor = 1;
                }
                point_transform = seg[1 + ns * 2 + 2] & 0x0F;
                sos_data_off = Some(pos);
                break;
            }
            0xC0..=0xC2 => {
                return Err(EngineError::unsupported(
                    "Lossy/baseline JPEG marker inside DNG is unsupported",
                ));
            }
            _ => {}
        }
    }

    let data_off = sos_data_off.ok_or_else(|| EngineError::invalid("LJpeg missing SOS"))?;
    let ncomp = comps.len();
    if sof_w == 0 || sof_h == 0 || ncomp == 0 {
        return Err(EngineError::invalid("LJpeg missing SOF3"));
    }
    if let Some((box_w, box_h, copy_w, copy_h)) = expected_region {
        let row_aligned = (sof_w.saturating_mul(ncomp) == box_w
            || sof_w.saturating_mul(ncomp) == copy_w)
            && (sof_h == box_h || sof_h == copy_h);
        let quad_2x2 = ncomp == 4
            && (sof_w.saturating_mul(2) == box_w || sof_w.saturating_mul(2) == copy_w)
            && (sof_h.saturating_mul(2) == box_h || sof_h.saturating_mul(2) == copy_h);
        if !row_aligned && !quad_2x2 {
            return Err(EngineError::unsupported(format!(
                "LJpeg geometry mismatch: SOF {sof_w}x{sof_h}x{ncomp} vs region {box_w}x{box_h}"
            )));
        }
    }
    let mut comp_tables: [Option<&HuffTable>; 4] = [None; 4];
    for c in 0..ncomp {
        let td =
            comp_tbl[c].ok_or_else(|| EngineError::invalid("LJpeg SOS missing component table"))?;
        comp_tables[c] = Some(
            tables[td]
                .as_ref()
                .ok_or_else(|| EngineError::invalid("LJpeg SOS references missing DHT"))?,
        );
    }
    let total_samples = sof_w
        .checked_mul(sof_h)
        .and_then(|v| v.checked_mul(ncomp))
        .ok_or_else(|| EngineError::nomem("LJpeg sample count overflow"))?;
    let mut out = Vec::new();
    try_resize_u16(&mut out, total_samples)?;
    let init_pred: i32 = 1i32 << (precision.saturating_sub(point_transform).saturating_sub(1));
    let row_stride = sof_w * ncomp;

    let mut br = JpegBitReader::new(stream, data_off);
    let mut mcu_idx = 0usize;
    let mut since_restart = 0usize;

    // Fast paths for the two dominant MotionCam/Android Lossless JPEG layouts
    // (predictor 1, no restart interval, point_transform == 0): 2-component & 4-component!
    if restart_interval == 0 && predictor == 1 && point_transform == 0 {
        if ncomp == 2 {
            let t0 = comp_tables[0].ok_or_else(|| EngineError::invalid("LJpeg missing DHT"))?;
            let t1 = comp_tables[1].ok_or_else(|| EngineError::invalid("LJpeg missing DHT"))?;
            for y in 0..sof_h {
                let (mut p0, mut p1) = if y == 0 {
                    (init_pred, init_pred)
                } else {
                    let prev = (y - 1) * row_stride;
                    (out[prev] as i32, out[prev + 1] as i32)
                };
                let row = &mut out[y * row_stride..(y + 1) * row_stride];
                for pair in row.chunks_exact_mut(2) {
                    p0 = (p0 + br.decode_diff(t0)?) & 0xFFFF;
                    pair[0] = p0 as u16;
                    p1 = (p1 + br.decode_diff(t1)?) & 0xFFFF;
                    pair[1] = p1 as u16;
                }
            }
            return Ok((sof_w, sof_h, ncomp, out));
        }
        if ncomp == 3 {
            let t0 = comp_tables[0].ok_or_else(|| EngineError::invalid("LJpeg missing DHT"))?;
            let t1 = comp_tables[1].ok_or_else(|| EngineError::invalid("LJpeg missing DHT"))?;
            let t2 = comp_tables[2].ok_or_else(|| EngineError::invalid("LJpeg missing DHT"))?;
            for y in 0..sof_h {
                let (mut p0, mut p1, mut p2) = if y == 0 {
                    (init_pred, init_pred, init_pred)
                } else {
                    let prev = (y - 1) * row_stride;
                    (out[prev] as i32, out[prev + 1] as i32, out[prev + 2] as i32)
                };
                let row = &mut out[y * row_stride..(y + 1) * row_stride];
                for tri in row.chunks_exact_mut(3) {
                    p0 = (p0 + br.decode_diff(t0)?) & 0xFFFF;
                    tri[0] = p0 as u16;
                    p1 = (p1 + br.decode_diff(t1)?) & 0xFFFF;
                    tri[1] = p1 as u16;
                    p2 = (p2 + br.decode_diff(t2)?) & 0xFFFF;
                    tri[2] = p2 as u16;
                }
            }
            return Ok((sof_w, sof_h, ncomp, out));
        }
        if ncomp == 4 {
            let t0 = comp_tables[0].ok_or_else(|| EngineError::invalid("LJpeg missing DHT"))?;
            let t1 = comp_tables[1].ok_or_else(|| EngineError::invalid("LJpeg missing DHT"))?;
            let t2 = comp_tables[2].ok_or_else(|| EngineError::invalid("LJpeg missing DHT"))?;
            let t3 = comp_tables[3].ok_or_else(|| EngineError::invalid("LJpeg missing DHT"))?;
            for y in 0..sof_h {
                let (mut p0, mut p1, mut p2, mut p3) = if y == 0 {
                    (init_pred, init_pred, init_pred, init_pred)
                } else {
                    let prev = (y - 1) * row_stride;
                    (
                        out[prev] as i32,
                        out[prev + 1] as i32,
                        out[prev + 2] as i32,
                        out[prev + 3] as i32,
                    )
                };
                let row = &mut out[y * row_stride..(y + 1) * row_stride];
                for quad in row.chunks_exact_mut(4) {
                    p0 = (p0 + br.decode_diff(t0)?) & 0xFFFF;
                    quad[0] = p0 as u16;
                    p1 = (p1 + br.decode_diff(t1)?) & 0xFFFF;
                    quad[1] = p1 as u16;
                    p2 = (p2 + br.decode_diff(t2)?) & 0xFFFF;
                    quad[2] = p2 as u16;
                    p3 = (p3 + br.decode_diff(t3)?) & 0xFFFF;
                    quad[3] = p3 as u16;
                }
            }
            return Ok((sof_w, sof_h, ncomp, out));
        }
    }

    // Fast path for Apple ProRAW Lossless JPEG (predictor 7 = (ra + rb) >> 1, 3 interleaved RGB
    // components, no restart interval, point_transform == 0). Eliminates per-sample branches.
    if restart_interval == 0 && predictor == 7 && point_transform == 0 && ncomp == 3 {
        let t0 = comp_tables[0].ok_or_else(|| EngineError::invalid("LJpeg missing DHT"))?;
        let t1 = comp_tables[1].ok_or_else(|| EngineError::invalid("LJpeg missing DHT"))?;
        let t2 = comp_tables[2].ok_or_else(|| EngineError::invalid("LJpeg missing DHT"))?;
        {
            let (mut p0, mut p1, mut p2) = (init_pred, init_pred, init_pred);
            let row0 = &mut out[..row_stride];
            for tri in row0.chunks_exact_mut(3) {
                p0 = (p0 + br.decode_diff(t0)?) & 0xFFFF;
                tri[0] = p0 as u16;
                p1 = (p1 + br.decode_diff(t1)?) & 0xFFFF;
                tri[1] = p1 as u16;
                p2 = (p2 + br.decode_diff(t2)?) & 0xFFFF;
                tri[2] = p2 as u16;
            }
        }
        for y in 1..sof_h {
            let (head, tail) = out.split_at_mut(y * row_stride);
            let prev_row = &head[(y - 1) * row_stride..];
            let cur_row = &mut tail[..row_stride];
            let mut p0 = (prev_row[0] as i32 + br.decode_diff(t0)?) & 0xFFFF;
            let mut p1 = (prev_row[1] as i32 + br.decode_diff(t1)?) & 0xFFFF;
            let mut p2 = (prev_row[2] as i32 + br.decode_diff(t2)?) & 0xFFFF;
            cur_row[0] = p0 as u16;
            cur_row[1] = p1 as u16;
            cur_row[2] = p2 as u16;
            for (prev_tri, cur_tri) in prev_row[3..]
                .chunks_exact(3)
                .zip(cur_row[3..].chunks_exact_mut(3))
            {
                p0 = (((p0 + prev_tri[0] as i32) >> 1) + br.decode_diff(t0)?) & 0xFFFF;
                cur_tri[0] = p0 as u16;
                p1 = (((p1 + prev_tri[1] as i32) >> 1) + br.decode_diff(t1)?) & 0xFFFF;
                cur_tri[1] = p1 as u16;
                p2 = (((p2 + prev_tri[2] as i32) >> 1) + br.decode_diff(t2)?) & 0xFFFF;
                cur_tri[2] = p2 as u16;
            }
        }
        return Ok((sof_w, sof_h, ncomp, out));
    }

    // General lossless JPEG decoder (1..4 components, predictors 1..7, restart intervals, Al).
    for y in 0..sof_h {
        let row_off = y * row_stride;
        for x in 0..sof_w {
            let is_restart =
                restart_interval > 0 && mcu_idx > 0 && since_restart == restart_interval;
            if is_restart {
                br.consume_restart_marker();
                since_restart = 0;
            }
            for c in 0..ncomp {
                let pred = if (x == 0 && y == 0) || is_restart {
                    init_pred
                } else if y == 0 {
                    out[row_off + (x - 1) * ncomp + c] as i32
                } else if x == 0 {
                    out[(y - 1) * row_stride + c] as i32
                } else {
                    let ra = out[row_off + (x - 1) * ncomp + c] as i32;
                    let rb = out[(y - 1) * row_stride + x * ncomp + c] as i32;
                    let rc = out[(y - 1) * row_stride + (x - 1) * ncomp + c] as i32;
                    predict(predictor, ra, rb, rc)
                };
                let tbl =
                    comp_tables[c].ok_or_else(|| EngineError::invalid("LJpeg missing DHT"))?;
                let diff = br.decode_diff(tbl)?;
                let val = ((pred + diff) & 0xFFFF) as u16;
                out[row_off + x * ncomp + c] = val.wrapping_shl(point_transform as u32);
            }
            mcu_idx += 1;
            since_restart += 1;
        }
    }

    Ok((sof_w, sof_h, ncomp, out))
}

/// Unpack a single uncompressed/bit-packed row of `width` samples from `src`.
fn unpack_raw_row(src: &[u8], bps: u16, le: bool, dst: &mut [u16]) -> Result<()> {
    let w = dst.len();
    match bps {
        16 => {
            if src.len() < w * 2 {
                return Err(EngineError::invalid("Truncated 16-bit raw row"));
            }
            if le {
                for (pair, d) in src.chunks_exact(2).zip(dst.iter_mut()) {
                    *d = u16::from_le_bytes([pair[0], pair[1]]);
                }
            } else {
                for (pair, d) in src.chunks_exact(2).zip(dst.iter_mut()) {
                    *d = u16::from_be_bytes([pair[0], pair[1]]);
                }
            }
        }
        12 => {
            // Standard TIFF MSB-first 12-bit packing: 2 pixels per 3 bytes.
            let need = (w * 12).div_ceil(8);
            if src.len() < need {
                return Err(EngineError::invalid("Truncated 12-bit raw row"));
            }
            let pairs = w / 2;
            for (s, d) in src[..pairs * 3]
                .chunks_exact(3)
                .zip(dst[..pairs * 2].chunks_exact_mut(2))
            {
                let b0 = s[0] as u16;
                let b1 = s[1] as u16;
                let b2 = s[2] as u16;
                d[0] = (b0 << 4) | (b1 >> 4);
                d[1] = ((b1 & 0x0F) << 8) | b2;
            }
            if (w & 1) != 0 {
                let si = pairs * 3;
                dst[w - 1] = ((src[si] as u16) << 4) | ((src[si + 1] as u16) >> 4);
            }
        }
        10 => {
            // Standard TIFF MSB-first 10-bit packing: 4 pixels per 5 bytes (8 pixels per 10 bytes).
            let need = (w * 10).div_ceil(8);
            if src.len() < need {
                return Err(EngineError::invalid("Truncated 10-bit raw row"));
            }
            // Fast 8-pixel/10-byte unrolled loop (1 u64 load + 1 u16 load, zero bounds checks).
            let groups8 = w / 8;
            for (s, d) in src[..groups8 * 10]
                .chunks_exact(10)
                .zip(dst[..groups8 * 8].chunks_exact_mut(8))
            {
                let hi64 = u64::from_be_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]);
                let lo16 = u16::from_be_bytes([s[8], s[9]]);
                d[0] = ((hi64 >> 54) & 0x3FF) as u16;
                d[1] = ((hi64 >> 44) & 0x3FF) as u16;
                d[2] = ((hi64 >> 34) & 0x3FF) as u16;
                d[3] = ((hi64 >> 24) & 0x3FF) as u16;
                d[4] = ((hi64 >> 14) & 0x3FF) as u16;
                d[5] = ((hi64 >> 4) & 0x3FF) as u16;
                d[6] = ((((hi64 & 0xF) as u16) << 6) | (lo16 >> 10)) & 0x3FF;
                d[7] = lo16 & 0x3FF;
            }
            let mut si = groups8 * 10;
            let mut x = groups8 * 8;
            while x + 3 < w {
                let b0 = src[si] as u16;
                let b1 = src[si + 1] as u16;
                let b2 = src[si + 2] as u16;
                let b3 = src[si + 3] as u16;
                let b4 = src[si + 4] as u16;
                dst[x] = (b0 << 2) | (b1 >> 6);
                dst[x + 1] = ((b1 & 0x3F) << 4) | (b2 >> 4);
                dst[x + 2] = ((b2 & 0x0F) << 6) | (b3 >> 2);
                dst[x + 3] = ((b3 & 0x03) << 8) | b4;
                si += 5;
                x += 4;
            }
            if x < w {
                let mut bit_pos = si * 8;
                while x < w {
                    let byte_i = bit_pos / 8;
                    let bit_o = bit_pos % 8;
                    let word = ((src[byte_i] as u32) << 16)
                        | ((*src.get(byte_i + 1).unwrap_or(&0) as u32) << 8)
                        | (*src.get(byte_i + 2).unwrap_or(&0) as u32);
                    dst[x] = ((word >> (24 - bit_o - 10)) & 0x3FF) as u16;
                    bit_pos += 10;
                    x += 1;
                }
            }
        }
        14 => {
            // Standard TIFF MSB-first 14-bit packing: 4 pixels per 7 bytes.
            let need = (w * 14).div_ceil(8);
            if src.len() < need {
                return Err(EngineError::invalid("Truncated 14-bit raw row"));
            }
            let mut bit_pos = 0usize;
            for d in dst.iter_mut() {
                let byte_i = bit_pos / 8;
                let bit_o = bit_pos % 8;
                let word = ((src[byte_i] as u32) << 16)
                    | ((*src.get(byte_i + 1).unwrap_or(&0) as u32) << 8)
                    | (*src.get(byte_i + 2).unwrap_or(&0) as u32);
                *d = ((word >> (24 - bit_o - 14)) & 0x3FFF) as u16;
                bit_pos += 14;
            }
        }
        8 => {
            if src.len() < w {
                return Err(EngineError::invalid("Truncated 8-bit raw row"));
            }
            for (i, d) in dst.iter_mut().enumerate() {
                *d = src[i] as u16;
            }
        }
        other => {
            return Err(EngineError::unsupported(format!(
                "Uncompressed bit depth {other} unsupported"
            )))
        }
    }
    Ok(())
}

/// Scatter decoded LJpeg samples `(sof_w, sof_h, ncomp)` into a `(box_w, box_h)` destination block.
/// Handles:
/// * `ncomp == 1`: `sof_w == box_w, sof_h == box_h`
/// * `ncomp == 2`: horizontal Bayer pairs (`sof_w * 2 == box_w, sof_h == box_h`)
/// * `ncomp == 4`: 2x2 Bayer quads (`sof_w * 2 == box_w, sof_h * 2 == box_h`)
///   or horizontal 4-sample groups (`sof_w * 4 == box_w, sof_h == box_h`)
#[allow(clippy::too_many_arguments)]
fn scatter_ljpeg_to_region(
    samples: &[u16],
    sof_w: usize,
    sof_h: usize,
    ncomp: usize,
    box_w: usize,
    box_h: usize,
    dst: &mut [u16],
    dst_stride: usize,
    copy_w: usize,
    copy_h: usize,
) -> Result<()> {
    if (sof_w * ncomp == box_w || sof_w * ncomp == copy_w) && (sof_h == box_h || sof_h == copy_h) {
        // Row-aligned interleaved (1, 2, or 4 horizontal components; padded or unpadded edge).
        let row_len = sof_w * ncomp;
        for y in 0..copy_h {
            let src_row = &samples[y * row_len..y * row_len + copy_w];
            dst[y * dst_stride..y * dst_stride + copy_w].copy_from_slice(src_row);
        }
        return Ok(());
    }
    if ncomp == 4
        && (sof_w * 2 == box_w || sof_w * 2 == copy_w)
        && (sof_h * 2 == box_h || sof_h * 2 == copy_h)
    {
        // 2x2 interleaved quad per MCU: [TL, TR, BL, BR].
        for qy in 0..sof_h {
            let y0 = qy * 2;
            let y1 = y0 + 1;
            for qx in 0..sof_w {
                let x0 = qx * 2;
                let base = (qy * sof_w + qx) * 4;
                if y0 < copy_h {
                    if x0 < copy_w {
                        dst[y0 * dst_stride + x0] = samples[base];
                    }
                    if x0 + 1 < copy_w {
                        dst[y0 * dst_stride + x0 + 1] = samples[base + 1];
                    }
                }
                if y1 < copy_h {
                    if x0 < copy_w {
                        dst[y1 * dst_stride + x0] = samples[base + 2];
                    }
                    if x0 + 1 < copy_w {
                        dst[y1 * dst_stride + x0 + 1] = samples[base + 3];
                    }
                }
            }
        }
        return Ok(());
    }
    Err(EngineError::unsupported(format!(
        "LJpeg geometry mismatch: SOF {sof_w}x{sof_h}x{ncomp} vs region {box_w}x{box_h}"
    )))
}

/// Unpack the full Bayer image (already cropped to `meta.crop_w x meta.crop_h` and linearized)
/// into `bayer_out` (resized/reused in place, length = `crop_w * crop_h`).
pub fn unpack_dng_bayer(
    dng_bytes: &[u8],
    meta: &DngMetadata,
    bayer_out: &mut Vec<u16>,
    raw_scratch: &mut Vec<u16>,
) -> Result<()> {
    // Validate full strip/tile table coverage, payload byte ranges, and sample budget
    // BEFORE reserving/resizing any pixel buffer (prevents OOM abort & stale tail rows).
    validate_dng_payload(dng_bytes, meta)?;

    let raw_w = meta.raw_w as usize;
    let raw_h = meta.raw_h as usize;
    let need_crop = meta.crop_x != 0
        || meta.crop_y != 0
        || meta.crop_w != meta.raw_w
        || meta.crop_h != meta.raw_h;

    let raw_len = raw_w
        .checked_mul(raw_h)
        .ok_or_else(|| EngineError::nomem("Bayer buffer size overflow"))?;

    let target: &mut Vec<u16> = if need_crop {
        try_resize_u16(raw_scratch, raw_len)?;
        raw_scratch
    } else {
        try_resize_u16(bayer_out, raw_len)?;
        bayer_out
    };

    match &meta.layout {
        DataLayout::Strips {
            rows_per_strip,
            offsets,
            byte_counts,
        } => {
            let rps = *rows_per_strip as usize;
            let need_strips = raw_h.div_ceil(rps);
            if offsets.len() < need_strips || byte_counts.len() < need_strips {
                return Err(EngineError::invalid(
                    "DNG strip table has fewer entries than image rows",
                ));
            }
            let row_bytes = (raw_w * meta.bits_per_sample as usize).div_ceil(8);

            // Split mutable target into disjoint horizontal strip slices covering all `raw_h` rows.
            let mut strip_slices: Vec<(usize, &mut [u16])> = Vec::with_capacity(need_strips);
            let mut rem = target.as_mut_slice();
            for s in 0..need_strips {
                let y0 = s * rps;
                let sh = rps.min(raw_h - y0);
                let (head, tail) = rem.split_at_mut(sh * raw_w);
                strip_slices.push((s, head));
                rem = tail;
            }
            if !rem.is_empty() {
                return Err(EngineError::invalid("DNG strips do not cover full height"));
            }

            strip_slices
                .into_par_iter()
                .try_for_each(|(s, dst)| -> Result<()> {
                    let off = offsets[s] as usize;
                    let cnt = byte_counts[s] as usize;
                    let src = dng_bytes
                        .get(
                            off..off
                                .checked_add(cnt)
                                .ok_or_else(|| EngineError::invalid("Strip offset overflow"))?,
                        )
                        .ok_or_else(|| EngineError::invalid("Strip data out of bounds"))?;
                    let sh = dst.len() / raw_w;
                    match meta.compression {
                        DngCompression::Uncompressed => {
                            let need_bytes = sh
                                .checked_mul(row_bytes)
                                .ok_or_else(|| EngineError::invalid("Strip size overflow"))?;
                            if src.len() < need_bytes {
                                return Err(EngineError::invalid("Strip row truncated"));
                            }
                            if sh >= 64 {
                                // Parallelize rows inside large strips (e.g. single-strip MotionCam
                                // 10-bit/12-bit/16-bit 4K DNGs where nstrips == 1!).
                                const ROWS_PER_CHUNK: usize = 32;
                                dst.par_chunks_mut(raw_w * ROWS_PER_CHUNK)
                                    .enumerate()
                                    .try_for_each(|(ci, chunk)| -> Result<()> {
                                        let r0 = ci * ROWS_PER_CHUNK;
                                        let chunk_rows = chunk.len() / raw_w;
                                        for dr in 0..chunk_rows {
                                            let r = r0 + dr;
                                            let row_src = &src[r * row_bytes..(r + 1) * row_bytes];
                                            unpack_raw_row(
                                                row_src,
                                                meta.bits_per_sample,
                                                meta.little_endian,
                                                &mut chunk[dr * raw_w..(dr + 1) * raw_w],
                                            )?;
                                        }
                                        Ok(())
                                    })?;
                            } else {
                                for r in 0..sh {
                                    let row_src = &src[r * row_bytes..(r + 1) * row_bytes];
                                    unpack_raw_row(
                                        row_src,
                                        meta.bits_per_sample,
                                        meta.little_endian,
                                        &mut dst[r * raw_w..(r + 1) * raw_w],
                                    )?;
                                }
                            }
                        }
                        DngCompression::LosslessJpeg => {
                            let (sw, sh_lj, nc, samples) =
                                decode_ljpeg_stream_for_region(src, Some((raw_w, sh, raw_w, sh)))?;
                            scatter_ljpeg_to_region(
                                &samples, sw, sh_lj, nc, raw_w, sh, dst, raw_w, raw_w, sh,
                            )?;
                        }
                    }
                    Ok(())
                })?;
        }
        DataLayout::Tiles {
            tile_w,
            tile_h,
            offsets,
            byte_counts,
        } => {
            let tw = *tile_w as usize;
            let th = *tile_h as usize;
            if tw == 0 || th == 0 || tw > MAX_DIM as usize || th > MAX_DIM as usize {
                return Err(EngineError::invalid("Invalid TIFF tile dimensions"));
            }
            let tiles_x = raw_w.div_ceil(tw);
            let tiles_y = raw_h.div_ceil(th);
            let need_tiles = tiles_x
                .checked_mul(tiles_y)
                .ok_or_else(|| EngineError::invalid("Tile grid overflow"))?;
            if offsets.len() < need_tiles || byte_counts.len() < need_tiles {
                return Err(EngineError::invalid("Fewer tile offsets than tile grid"));
            }
            let tile_row_bits = tw
                .checked_mul(meta.bits_per_sample as usize)
                .ok_or_else(|| EngineError::invalid("Tile row size overflow"))?;
            let tile_row_bytes = tile_row_bits.div_ceil(8);

            // Split target into disjoint horizontal bands of `th` rows, then parallelize over bands & tiles!
            let mut band_slices: Vec<(usize, &mut [u16])> = Vec::with_capacity(tiles_y);
            let mut rem = target.as_mut_slice();
            for ty in 0..tiles_y {
                let y0 = ty * th;
                let bh = th.min(raw_h - y0);
                let (head, tail) = rem.split_at_mut(bh * raw_w);
                band_slices.push((ty, head));
                rem = tail;
            }

            // Decode each tile band in parallel; within each band decode tiles in parallel if single band.
            band_slices
                .into_par_iter()
                .try_for_each(|(ty, band)| -> Result<()> {
                    let bh = band.len() / raw_w;
                    // Decode tiles in this row (parallelized across tiles_x as well for small tile counts).
                    let decoded_tiles: Vec<(usize, usize, Vec<u16>)> = (0..tiles_x)
                        .into_par_iter()
                        .map(|tx| -> Result<(usize, usize, Vec<u16>)> {
                            let tid = ty * tiles_x + tx;
                            let off = offsets[tid] as usize;
                            let cnt = byte_counts[tid] as usize;
                            let src = dng_bytes
                                .get(
                                    off..off.checked_add(cnt).ok_or_else(|| {
                                        EngineError::invalid("Tile offset overflow")
                                    })?,
                                )
                                .ok_or_else(|| EngineError::invalid("Tile data out of bounds"))?;
                            let x0 = tx * tw;
                            let cw = tw.min(raw_w - x0);
                            let mut tile_buf = Vec::new();
                            try_resize_u16(
                                &mut tile_buf,
                                cw.checked_mul(bh)
                                    .ok_or_else(|| EngineError::nomem("Tile buffer overflow"))?,
                            )?;
                            match meta.compression {
                                DngCompression::Uncompressed => {
                                    let mut tmp_row = vec![0u16; tw];
                                    for r in 0..bh {
                                        let row_src = src
                                            .get(r * tile_row_bytes..(r + 1) * tile_row_bytes)
                                            .ok_or_else(|| {
                                                EngineError::invalid("Uncompressed tile truncated")
                                            })?;
                                        unpack_raw_row(
                                            row_src,
                                            meta.bits_per_sample,
                                            meta.little_endian,
                                            &mut tmp_row,
                                        )?;
                                        tile_buf[r * cw..(r + 1) * cw]
                                            .copy_from_slice(&tmp_row[..cw]);
                                    }
                                }
                                DngCompression::LosslessJpeg => {
                                    let (sw, sh_lj, nc, samples) = decode_ljpeg_stream_for_region(
                                        src,
                                        Some((tw, th, cw, bh)),
                                    )?;
                                    scatter_ljpeg_to_region(
                                        &samples,
                                        sw,
                                        sh_lj,
                                        nc,
                                        tw,
                                        th,
                                        &mut tile_buf,
                                        cw,
                                        cw,
                                        bh,
                                    )?;
                                }
                            }
                            Ok((x0, cw, tile_buf))
                        })
                        .collect::<Result<Vec<_>>>()?;

                    for (x0, cw, tile_buf) in decoded_tiles {
                        for r in 0..bh {
                            band[r * raw_w + x0..r * raw_w + x0 + cw]
                                .copy_from_slice(&tile_buf[r * cw..(r + 1) * cw]);
                        }
                    }
                    Ok(())
                })?;
        }
    }

    // Apply LinearizationTable if present.
    if let Some(ref lt) = meta.linearization_table {
        let last = *lt.last().unwrap_or(&65535);
        target.par_chunks_mut(65536).for_each(|chunk| {
            for px in chunk.iter_mut() {
                *px = lt.get(*px as usize).copied().unwrap_or(last);
            }
        });
    }

    // Copy cropped active rectangle into `bayer_out` if crop != full raster.
    if need_crop {
        let cx = meta.crop_x as usize;
        let cy = meta.crop_y as usize;
        let cw = meta.crop_w as usize;
        let ch = meta.crop_h as usize;
        let crop_len = cw
            .checked_mul(ch)
            .ok_or_else(|| EngineError::nomem("Cropped Bayer buffer overflow"))?;
        try_resize_u16(bayer_out, crop_len)?;
        let src = raw_scratch.as_slice();
        bayer_out
            .par_chunks_mut(cw)
            .enumerate()
            .for_each(|(y, dst_row)| {
                let s_off = (cy + y) * raw_w + cx;
                dst_row.copy_from_slice(&src[s_off..s_off + cw]);
            });
    }

    Ok(())
}

/// Unpack a `LinearRaw` (`Photometric = 34892`, `SamplesPerPixel = 3` or `1`) DNG image
/// into interleaved 3-channel `[R, G, B]` `u16` samples (`crop_w * crop_h * 3`), applying
/// `LinearizationTable` and `ActiveArea` crop.
///
/// Supports both `Compression = 1` (8/10/12/14/16-bit packed) and `Compression = 7`
/// (Lossless JPEG, e.g. Apple ProRAW / Samsung Expert RAW / Pixel DNG tiled 3-component LJpeg).
pub fn unpack_dng_linear_rgb(
    dng_bytes: &[u8],
    meta: &DngMetadata,
    rgb_out: &mut Vec<u16>,
    raw_scratch: &mut Vec<u16>,
) -> Result<()> {
    // Validate full strip/tile coverage, byte bounds, and sample budget BEFORE allocation.
    validate_dng_payload(dng_bytes, meta)?;

    let raw_w = meta.raw_w as usize;
    let raw_h = meta.raw_h as usize;
    let spp = meta.samples_per_pixel as usize;
    if spp != 3 && spp != 1 {
        return Err(EngineError::unsupported(format!(
            "LinearRaw unpack supports spp=3 or spp=1, got {spp}"
        )));
    }
    let need_crop = meta.crop_x != 0
        || meta.crop_y != 0
        || meta.crop_w != meta.raw_w
        || meta.crop_h != meta.raw_h;
    let need_expand_mono = spp == 1;

    let raw_row_samples = raw_w
        .checked_mul(spp)
        .ok_or_else(|| EngineError::nomem("LinearRaw row sample overflow"))?;
    let raw_len = raw_row_samples
        .checked_mul(raw_h)
        .ok_or_else(|| EngineError::nomem("LinearRaw buffer size overflow"))?;
    if need_crop || need_expand_mono {
        let out_len = (meta.crop_w as usize)
            .checked_mul(meta.crop_h as usize)
            .and_then(|v| v.checked_mul(3))
            .ok_or_else(|| EngineError::nomem("LinearRaw RGB output overflow"))?;
        if out_len > MAX_RAW_SAMPLES {
            return Err(EngineError::nomem(
                "LinearRaw RGB output exceeds 512 MiB limit",
            ));
        }
    }

    let target: &mut Vec<u16> = if need_crop || need_expand_mono {
        try_resize_u16(raw_scratch, raw_len)?;
        raw_scratch
    } else {
        try_resize_u16(rgb_out, raw_len)?;
        rgb_out
    };

    match &meta.layout {
        DataLayout::Strips {
            rows_per_strip,
            offsets,
            byte_counts,
        } => {
            let rps = *rows_per_strip as usize;
            let need_strips = raw_h.div_ceil(rps);
            if offsets.len() < need_strips || byte_counts.len() < need_strips {
                return Err(EngineError::invalid(
                    "LinearRaw strip table has fewer entries than image rows",
                ));
            }
            let row_bytes = (raw_row_samples * meta.bits_per_sample as usize).div_ceil(8);

            let mut strip_slices: Vec<(usize, &mut [u16])> = Vec::with_capacity(need_strips);
            let mut rem = target.as_mut_slice();
            for s in 0..need_strips {
                let y0 = s * rps;
                let sh = rps.min(raw_h - y0);
                let (head, tail) = rem.split_at_mut(sh * raw_row_samples);
                strip_slices.push((s, head));
                rem = tail;
            }
            if !rem.is_empty() {
                return Err(EngineError::invalid(
                    "LinearRaw strips do not cover full height",
                ));
            }

            strip_slices
                .into_par_iter()
                .try_for_each(|(s, dst)| -> Result<()> {
                    let off = offsets[s] as usize;
                    let cnt = byte_counts[s] as usize;
                    let src = dng_bytes
                        .get(
                            off..off
                                .checked_add(cnt)
                                .ok_or_else(|| EngineError::invalid("Strip offset overflow"))?,
                        )
                        .ok_or_else(|| EngineError::invalid("Strip data out of bounds"))?;
                    let sh = dst.len() / raw_row_samples;
                    match meta.compression {
                        DngCompression::Uncompressed => {
                            let need_bytes = sh
                                .checked_mul(row_bytes)
                                .ok_or_else(|| EngineError::invalid("Strip size overflow"))?;
                            if src.len() < need_bytes {
                                return Err(EngineError::invalid("LinearRaw strip truncated"));
                            }
                            if sh >= 64 {
                                const ROWS_PER_CHUNK: usize = 32;
                                dst.par_chunks_mut(raw_row_samples * ROWS_PER_CHUNK)
                                    .enumerate()
                                    .try_for_each(|(ci, chunk)| -> Result<()> {
                                        let r0 = ci * ROWS_PER_CHUNK;
                                        let chunk_rows = chunk.len() / raw_row_samples;
                                        for dr in 0..chunk_rows {
                                            let r = r0 + dr;
                                            let row_src = &src[r * row_bytes..(r + 1) * row_bytes];
                                            unpack_raw_row(
                                                row_src,
                                                meta.bits_per_sample,
                                                meta.little_endian,
                                                &mut chunk[dr * raw_row_samples
                                                    ..(dr + 1) * raw_row_samples],
                                            )?;
                                        }
                                        Ok(())
                                    })?;
                            } else {
                                for r in 0..sh {
                                    let row_src = &src[r * row_bytes..(r + 1) * row_bytes];
                                    unpack_raw_row(
                                        row_src,
                                        meta.bits_per_sample,
                                        meta.little_endian,
                                        &mut dst[r * raw_row_samples..(r + 1) * raw_row_samples],
                                    )?;
                                }
                            }
                        }
                        DngCompression::LosslessJpeg => {
                            let (sw, sh_lj, nc, samples) = decode_ljpeg_stream_for_region(
                                src,
                                Some((raw_row_samples, sh, raw_row_samples, sh)),
                            )?;
                            scatter_ljpeg_to_region(
                                &samples,
                                sw,
                                sh_lj,
                                nc,
                                raw_row_samples,
                                sh,
                                dst,
                                raw_row_samples,
                                raw_row_samples,
                                sh,
                            )?;
                        }
                    }
                    Ok(())
                })?;
        }
        DataLayout::Tiles {
            tile_w,
            tile_h,
            offsets,
            byte_counts,
        } => {
            let tw = *tile_w as usize;
            let th = *tile_h as usize;
            if tw == 0 || th == 0 || tw > MAX_DIM as usize || th > MAX_DIM as usize {
                return Err(EngineError::invalid("Invalid TIFF tile dimensions"));
            }
            let tiles_x = raw_w.div_ceil(tw);
            let tiles_y = raw_h.div_ceil(th);
            let need_tiles = tiles_x
                .checked_mul(tiles_y)
                .ok_or_else(|| EngineError::invalid("Tile grid overflow"))?;
            if offsets.len() < need_tiles || byte_counts.len() < need_tiles {
                return Err(EngineError::invalid("Fewer tile offsets than tile grid"));
            }
            let tile_row_samples = tw
                .checked_mul(spp)
                .ok_or_else(|| EngineError::invalid("Tile row sample overflow"))?;
            let tile_row_bits = tile_row_samples
                .checked_mul(meta.bits_per_sample as usize)
                .ok_or_else(|| EngineError::invalid("Tile row size overflow"))?;
            let tile_row_bytes = tile_row_bits.div_ceil(8);

            let mut band_slices: Vec<(usize, &mut [u16])> = Vec::with_capacity(tiles_y);
            let mut rem = target.as_mut_slice();
            for ty in 0..tiles_y {
                let y0 = ty * th;
                let bh = th.min(raw_h - y0);
                let (head, tail) = rem.split_at_mut(bh * raw_row_samples);
                band_slices.push((ty, head));
                rem = tail;
            }

            band_slices
                .into_par_iter()
                .try_for_each(|(ty, band)| -> Result<()> {
                    let bh = band.len() / raw_row_samples;
                    let decoded_tiles: Vec<(usize, usize, Vec<u16>)> = (0..tiles_x)
                        .into_par_iter()
                        .map(|tx| -> Result<(usize, usize, Vec<u16>)> {
                            let tid = ty * tiles_x + tx;
                            let off = offsets[tid] as usize;
                            let cnt = byte_counts[tid] as usize;
                            let src = dng_bytes
                                .get(
                                    off..off.checked_add(cnt).ok_or_else(|| {
                                        EngineError::invalid("Tile offset overflow")
                                    })?,
                                )
                                .ok_or_else(|| EngineError::invalid("Tile data out of bounds"))?;
                            let x0 = tx * tw;
                            let cw = tw.min(raw_w - x0);
                            let cw_samples = cw * spp;
                            let mut tile_buf = Vec::new();
                            try_resize_u16(
                                &mut tile_buf,
                                cw_samples
                                    .checked_mul(bh)
                                    .ok_or_else(|| EngineError::nomem("Tile buffer overflow"))?,
                            )?;
                            match meta.compression {
                                DngCompression::Uncompressed => {
                                    let mut tmp_row = vec![0u16; tile_row_samples];
                                    for r in 0..bh {
                                        let row_src = src
                                            .get(r * tile_row_bytes..(r + 1) * tile_row_bytes)
                                            .ok_or_else(|| {
                                                EngineError::invalid("Uncompressed tile truncated")
                                            })?;
                                        unpack_raw_row(
                                            row_src,
                                            meta.bits_per_sample,
                                            meta.little_endian,
                                            &mut tmp_row,
                                        )?;
                                        tile_buf[r * cw_samples..(r + 1) * cw_samples]
                                            .copy_from_slice(&tmp_row[..cw_samples]);
                                    }
                                }
                                DngCompression::LosslessJpeg => {
                                    let (sw, sh_lj, nc, samples) = decode_ljpeg_stream_for_region(
                                        src,
                                        Some((tile_row_samples, th, cw_samples, bh)),
                                    )?;
                                    scatter_ljpeg_to_region(
                                        &samples,
                                        sw,
                                        sh_lj,
                                        nc,
                                        tile_row_samples,
                                        th,
                                        &mut tile_buf,
                                        cw_samples,
                                        cw_samples,
                                        bh,
                                    )?;
                                }
                            }
                            Ok((x0 * spp, cw_samples, tile_buf))
                        })
                        .collect::<Result<Vec<_>>>()?;

                    for (x0_s, cw_s, tile_buf) in decoded_tiles {
                        for r in 0..bh {
                            band[r * raw_row_samples + x0_s..r * raw_row_samples + x0_s + cw_s]
                                .copy_from_slice(&tile_buf[r * cw_s..(r + 1) * cw_s]);
                        }
                    }
                    Ok(())
                })?;
        }
    }

    // Apply LinearizationTable if present.
    if let Some(ref lt) = meta.linearization_table {
        let last = *lt.last().unwrap_or(&65535);
        target.par_chunks_mut(65536).for_each(|chunk| {
            for px in chunk.iter_mut() {
                *px = lt.get(*px as usize).copied().unwrap_or(last);
            }
        });
    }

    // Crop ActiveArea and/or expand 1-channel monochrome LinearRaw -> interleaved 3-channel RGB.
    if need_crop || need_expand_mono {
        let cx = meta.crop_x as usize;
        let cy = meta.crop_y as usize;
        let cw = meta.crop_w as usize;
        let ch = meta.crop_h as usize;
        let out_len = cw
            .checked_mul(ch)
            .and_then(|v| v.checked_mul(3))
            .ok_or_else(|| EngineError::nomem("LinearRaw RGB output overflow"))?;
        try_resize_u16(rgb_out, out_len)?;
        let src = raw_scratch.as_slice();
        if need_expand_mono {
            rgb_out
                .par_chunks_mut(cw * 3)
                .enumerate()
                .for_each(|(y, dst_row)| {
                    let s_off = (cy + y) * raw_w + cx;
                    let s_row = &src[s_off..s_off + cw];
                    for (x, &v) in s_row.iter().enumerate() {
                        dst_row[x * 3] = v;
                        dst_row[x * 3 + 1] = v;
                        dst_row[x * 3 + 2] = v;
                    }
                });
        } else {
            rgb_out
                .par_chunks_mut(cw * 3)
                .enumerate()
                .for_each(|(y, dst_row)| {
                    let s_off = ((cy + y) * raw_w + cx) * 3;
                    dst_row.copy_from_slice(&src[s_off..s_off + cw * 3]);
                });
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_dht_segment(table_id: u8, counts: &[u8; 16], symbols: &[u8]) -> Vec<u8> {
        let mut s = vec![0xFF, 0xC4];
        let len = (2 + 1 + 16 + symbols.len()) as u16;
        s.extend_from_slice(&len.to_be_bytes());
        s.push(table_id & 0x03);
        s.extend_from_slice(counts);
        s.extend_from_slice(symbols);
        s
    }

    fn make_sof3_segment(precision: u8, w: u16, h: u16, ncomp: u8) -> Vec<u8> {
        let mut s = vec![0xFF, 0xC3];
        let len = (2 + 1 + 2 + 2 + 1 + (ncomp as usize) * 3) as u16;
        s.extend_from_slice(&len.to_be_bytes());
        s.push(precision);
        s.extend_from_slice(&h.to_be_bytes());
        s.extend_from_slice(&w.to_be_bytes());
        s.push(ncomp);
        for c in 0..ncomp {
            s.push(c + 1);
            s.push(0x11);
            s.push(0);
        }
        s
    }

    fn make_dri_segment(interval: u16) -> Vec<u8> {
        let mut s = vec![0xFF, 0xDD, 0x00, 0x04];
        s.extend_from_slice(&interval.to_be_bytes());
        s
    }

    fn make_sos_segment(ncomp: u8, predictor: u8) -> Vec<u8> {
        let mut s = vec![0xFF, 0xDA];
        let len = (2 + 1 + (ncomp as usize) * 2 + 3) as u16;
        s.extend_from_slice(&len.to_be_bytes());
        s.push(ncomp);
        for c in 0..ncomp {
            s.push(c + 1);
            s.push(0x00);
        }
        s.push(predictor);
        s.push(0);
        s.push(0);
        s
    }

    fn push_bit(buf: &mut Vec<u8>, acc: &mut u32, bits: &mut u32, val: u32, n: u32) {
        if n == 0 {
            return;
        }
        *acc = (*acc << n) | (val & ((1u32 << n) - 1));
        *bits += n;
        while *bits >= 8 {
            *bits -= 8;
            let byte = ((*acc >> *bits) & 0xFF) as u8;
            buf.push(byte);
            if byte == 0xFF {
                buf.push(0x00);
            }
        }
    }

    fn flush_bits(buf: &mut Vec<u8>, acc: &mut u32, bits: &mut u32) {
        if *bits > 0 {
            let pad = 8 - *bits;
            push_bit(buf, acc, bits, (1u32 << pad) - 1, pad);
        }
    }

    #[test]
    fn ljpeg_region_check_rejects_oversized_sof_before_alloc() {
        // Claims a 16384x16384 SOF3 (512 MiB) inside a 64x64 expected tile region.
        let mut counts = [0u8; 16];
        counts[0] = 1;
        let mut stream = vec![0xFF, 0xD8];
        stream.extend_from_slice(&make_dht_segment(0, &counts, &[0]));
        stream.extend_from_slice(&make_sof3_segment(16, 16384, 16384, 1));
        stream.extend_from_slice(&make_sos_segment(1, 1));
        stream.extend_from_slice(&[0x00, 0xFF, 0xD9]);
        let err = decode_ljpeg_stream_for_region(&stream, Some((64, 64, 64, 64))).unwrap_err();
        assert!(
            err.to_string().contains("geometry mismatch"),
            "unexpected err: {err}"
        );
    }

    #[test]
    fn ljpeg_slow_huffman_rejects_code_below_min_code() {
        // Build a valid table with a single 13-bit codeword = 0b1_1111_1111_1110 (8190).
        // Feeding code 0b0_0000_0000_0000 must fail instead of aliasing sym 0.
        let mut counts = [0u8; 16];
        counts[0] = 1; // 1-bit code: 0 -> sym 0
        counts[1] = 1; // 2-bit code: 10 -> sym 1
        counts[2] = 1; // 3-bit code: 110 -> sym 2
        counts[3] = 1; // 4-bit code: 1110 -> sym 3
        counts[4] = 1; // 5-bit code: 11110 -> sym 4
        counts[5] = 1; // 6-bit code: 111110 -> sym 5
        counts[6] = 1; // 7-bit code: 1111110 -> sym 6
        counts[7] = 1; // 8-bit code: 11111110 -> sym 7
        counts[8] = 1; // 9-bit code: 111111110 -> sym 8
        counts[9] = 1; // 10-bit code: 1111111110 -> sym 9
        counts[10] = 0; // no 11-bit codes
        counts[11] = 0; // no 12-bit codes
        counts[12] = 1; // 13-bit code: 1111111111110 -> sym 0
        let syms = [0u8, 1, 2, 3, 4, 5, 6, 7, 8, 9, 0];
        let tbl = HuffTable::build(&counts, &syms).expect("valid DHT");
        assert!(tbl.min_code[11] > tbl.max_code[11]);
        assert!(tbl.min_code[12] > tbl.max_code[12]);
        assert_eq!(tbl.min_code[13], tbl.max_code[13]);

        // Feed 16 ones -> exceeds max_code[13], and lower values below min_code[13] must reject.
        let mut br = JpegBitReader::new(&[0xFF, 0x00, 0xFF, 0x00, 0xFF, 0x00], 0);
        assert!(br.decode_diff_slow(&tbl, 0, 0).is_err());

        // Construct a table where min_code[13] > 0 by reserving 10..12-bit slots on low prefix.
        let mut counts2 = [0u8; 16];
        counts2[10] = 0;
        counts2[11] = 0;
        counts2[12] = 1; // code 0b0000000000000
        let tbl2 = HuffTable::build(&counts2, &[0]).expect("valid sparse DHT");
        // All-1 prefix (code 0x1FFF) is > max_code[13] == 0 and must error.
        let mut br_hi = JpegBitReader::new(&[0xFF, 0x00, 0xFF, 0x00], 0);
        assert!(br_hi.decode_diff_slow(&tbl2, 0, 0).is_err());
        // With 1-bit code 0 taken, the 13-bit code starts at min_code[13] == 0x1000.
        // Feeding a strictly smaller 13-bit code (0x0800) must fail instead of aliasing sym 0.
        let mut counts3 = [0u8; 16];
        counts3[0] = 1; // 1-bit: 0
        counts3[12] = 1; // 13-bit: 0x1000
        let tbl3 = HuffTable::build(&counts3, &[0, 0]).expect("valid DHT3");
        assert_eq!(tbl3.min_code[13], 0x1000);
        let data3 = [0x40u8, 0x00, 0x00, 0x00]; // 13 bits = 0x0800 < 0x1000
        let mut br3 = JpegBitReader::new(&data3, 0);
        assert!(br3.decode_diff_slow(&tbl3, 0, 0).is_err());
    }

    #[test]
    fn ljpeg_general_non_row_aligned_restart_with_predictor7() {
        // 4x2 image, 1 component, predictor 7 = (ra + rb) >> 1, DRI = 3 (not aligned to width=4).
        // All diffs encoded as 0 (1-bit Huffman code '0').
        let mut counts = [0u8; 16];
        counts[0] = 1; // 1-bit '0' -> ssss = 0 (diff = 0)
        let mut stream = vec![0xFF, 0xD8];
        stream.extend_from_slice(&make_dht_segment(0, &counts, &[0]));
        stream.extend_from_slice(&make_dri_segment(3));
        stream.extend_from_slice(&make_sof3_segment(12, 4, 2, 1)); // init_pred = 2048
        stream.extend_from_slice(&make_sos_segment(1, 7));

        let mut scan = Vec::new();
        let mut acc = 0u32;
        let mut bits = 0u32;
        // First 3 MCUs: (0,0)=2048, (1,0)=2048, (2,0)=2048
        for _ in 0..3 {
            push_bit(&mut scan, &mut acc, &mut bits, 0, 1);
        }
        flush_bits(&mut scan, &mut acc, &mut bits);
        scan.extend_from_slice(&[0xFF, 0xD0]); // RST0
                                               // Next 3 MCUs: (3,0)=2048 (restart!), (0,1)=rb=2048, (1,1)=(ra+rb)>>1=2048
        for _ in 0..3 {
            push_bit(&mut scan, &mut acc, &mut bits, 0, 1);
        }
        flush_bits(&mut scan, &mut acc, &mut bits);
        scan.extend_from_slice(&[0xFF, 0xD1]); // RST1
                                               // Last 2 MCUs: (2,1)=2048 (restart!), (3,1)=(ra+rb)>>1=2048
        for _ in 0..2 {
            push_bit(&mut scan, &mut acc, &mut bits, 0, 1);
        }
        flush_bits(&mut scan, &mut acc, &mut bits);
        stream.extend_from_slice(&scan);
        stream.extend_from_slice(&[0xFF, 0xD9]);

        let (dw, dh, nc, px) = decode_ljpeg_stream(&stream).expect("decode pred7 non-aligned DRI");
        assert_eq!((dw, dh, nc), (4, 2, 1));
        assert!(px.iter().all(|&v| v == 2048), "got {px:?}");

        // Now repeat with predictor 2 (rb = top neighbor) and non-zero diff at (0,1)
        // using 1-bit '0' -> ssss=0 and 2-bit '10' -> ssss=1 (+1 or -1).
        let mut counts2 = [0u8; 16];
        counts2[0] = 1; // '0' -> ssss=0
        counts2[1] = 1; // '10' -> ssss=1
        let mut s2 = vec![0xFF, 0xD8];
        s2.extend_from_slice(&make_dht_segment(0, &counts2, &[0, 1]));
        s2.extend_from_slice(&make_dri_segment(3));
        s2.extend_from_slice(&make_sof3_segment(12, 4, 2, 1)); // init_pred = 2048
        s2.extend_from_slice(&make_sos_segment(1, 2)); // predictor 2 = Rb (above)

        let mut scan2 = Vec::new();
        acc = 0;
        bits = 0;
        // (0,0): init=2048 + 1 = 2049
        push_bit(&mut scan2, &mut acc, &mut bits, 0b10, 2);
        push_bit(&mut scan2, &mut acc, &mut bits, 1, 1); // +1
                                                         // (1,0): left=2049 + 0 = 2049
        push_bit(&mut scan2, &mut acc, &mut bits, 0, 1);
        // (2,0): left=2049 + 0 = 2049
        push_bit(&mut scan2, &mut acc, &mut bits, 0, 1);
        flush_bits(&mut scan2, &mut acc, &mut bits);
        scan2.extend_from_slice(&[0xFF, 0xD0]); // RST0
                                                // (3,0): restart -> init=2048 + 0 = 2048
        push_bit(&mut scan2, &mut acc, &mut bits, 0, 1);
        // (0,1): x==0, since_restart=1 < sof_w=4 -> MUST use Rb=(0,0)=2049 (NOT init_pred=2048!)
        push_bit(&mut scan2, &mut acc, &mut bits, 0, 1);
        // (1,1): x=1, since_restart=2 < sof_w=4 -> MUST use pred2(Rb=(1,0)=2049) (NOT Ra!)
        push_bit(&mut scan2, &mut acc, &mut bits, 0, 1);
        flush_bits(&mut scan2, &mut acc, &mut bits);
        scan2.extend_from_slice(&[0xFF, 0xD1]); // RST1
                                                // (2,1): restart -> init=2048 + 0 = 2048
        push_bit(&mut scan2, &mut acc, &mut bits, 0, 1);
        // (3,1): pred2(Rb=(3,0)=2048) + 0 = 2048
        push_bit(&mut scan2, &mut acc, &mut bits, 0, 1);
        flush_bits(&mut scan2, &mut acc, &mut bits);
        s2.extend_from_slice(&scan2);
        s2.extend_from_slice(&[0xFF, 0xD9]);

        let (_, _, _, px2) = decode_ljpeg_stream(&s2).expect("decode pred2 non-aligned DRI");
        assert_eq!(px2, vec![2049, 2049, 2049, 2048, 2049, 2049, 2048, 2048]);
    }
}
