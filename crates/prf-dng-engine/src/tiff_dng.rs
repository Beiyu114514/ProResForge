//! Zero-copy TIFF / CinemaDNG IFD metadata parser.
//!
//! Supports Little-Endian (`II`) and Big-Endian (`MM`) classic TIFF/DNG files,
//! walking IFD0 + `SubIFDs` to locate the full-resolution Bayer CFA image
//! (`NewSubfileType == 0`, `PhotometricInterpretation == 32803`) while merging
//! camera-level DNG tags (`ColorMatrix1/2`, `AsShotNeutral`, `ForwardMatrix1/2`,
//! etc.) from IFD0.

use crate::error::{EngineError, Result};

const MAX_DIM: u32 = 16_384;
const MAX_IFD_ENTRIES: usize = 2048;
const MAX_SUBIFDS: usize = 16;

// Standard TIFF / DNG tag IDs.
const TAG_NEW_SUBFILE_TYPE: u16 = 254;
const TAG_IMAGE_WIDTH: u16 = 256;
const TAG_IMAGE_LENGTH: u16 = 257;
const TAG_BITS_PER_SAMPLE: u16 = 258;
const TAG_COMPRESSION: u16 = 259;
const TAG_PHOTOMETRIC: u16 = 262;
const TAG_STRIP_OFFSETS: u16 = 273;
const TAG_SAMPLES_PER_PIXEL: u16 = 277;
const TAG_ROWS_PER_STRIP: u16 = 278;
const TAG_STRIP_BYTE_COUNTS: u16 = 279;
const TAG_TILE_WIDTH: u16 = 322;
const TAG_TILE_LENGTH: u16 = 323;
const TAG_TILE_OFFSETS: u16 = 324;
const TAG_TILE_BYTE_COUNTS: u16 = 325;
const TAG_SUB_IFDS: u16 = 330;
const TAG_CFA_REPEAT_DIM: u16 = 33421;
const TAG_CFA_PATTERN: u16 = 33422;
const TAG_LINEARIZATION_TABLE: u16 = 50712;
const TAG_BLACK_LEVEL_REPEAT_DIM: u16 = 50713;
const TAG_BLACK_LEVEL: u16 = 50714;
const TAG_WHITE_LEVEL: u16 = 50717;
const TAG_COLOR_MATRIX_1: u16 = 50721;
const TAG_COLOR_MATRIX_2: u16 = 50722;
const TAG_CAMERA_CALIBRATION_1: u16 = 50723;
const TAG_CAMERA_CALIBRATION_2: u16 = 50724;
const TAG_AS_SHOT_NEUTRAL: u16 = 50728;
const TAG_AS_SHOT_WHITE_XY: u16 = 50729;
const TAG_CALIBRATION_ILLUMINANT_1: u16 = 50778;
const TAG_CALIBRATION_ILLUMINANT_2: u16 = 50779;
const TAG_ACTIVE_AREA: u16 = 50829;
const TAG_FORWARD_MATRIX_1: u16 = 50964;
const TAG_FORWARD_MATRIX_2: u16 = 50965;

/// Bayer 2x2 CFA layout at origin `(0, 0)` of the cropped active image.
/// Each entry is `0 = Red`, `1 = Green`, `2 = Blue`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CfaPattern(pub [u8; 4]);

impl CfaPattern {
    pub const RGGB: Self = Self([0, 1, 1, 2]);
    pub const GRBG: Self = Self([1, 0, 2, 1]);
    pub const GBRG: Self = Self([1, 2, 0, 1]);
    pub const BGGR: Self = Self([2, 1, 1, 0]);

    /// Color channel (`0=R, 1=G, 2=B`) at pixel `(x, y)`.
    #[inline(always)]
    pub fn color_at(&self, x: usize, y: usize) -> u8 {
        self.0[((y & 1) << 1) | (x & 1)]
    }

    /// Shift CFA phase when cropping origin `(dx, dy)` from the full raw buffer.
    pub fn shifted(&self, dx: u32, dy: u32) -> Self {
        let sx = (dx & 1) as usize;
        let sy = (dy & 1) as usize;
        Self([
            self.color_at(sx, sy),
            self.color_at(sx + 1, sy),
            self.color_at(sx, sy + 1),
            self.color_at(sx + 1, sy + 1),
        ])
    }

    /// Validate that this is a standard 2x2 RGGB-family Bayer pattern (1 R, 2 G, 1 B on diagonals).
    pub fn is_valid_bayer(&self) -> bool {
        let mut counts = [0u8; 3];
        for &c in &self.0 {
            if c > 2 {
                return false;
            }
            counts[c as usize] += 1;
        }
        // R and B must sit on opposite diagonal corners; G on the other diagonal.
        counts == [1, 2, 1]
            && ((self.0[0] == 1 && self.0[3] == 1) || (self.0[1] == 1 && self.0[2] == 1))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DngCompression {
    Uncompressed,
    LosslessJpeg,
}

#[derive(Debug, Clone)]
pub enum DataLayout {
    Strips {
        rows_per_strip: u32,
        offsets: Vec<u32>,
        byte_counts: Vec<u32>,
    },
    Tiles {
        tile_w: u32,
        tile_h: u32,
        offsets: Vec<u32>,
        byte_counts: Vec<u32>,
    },
}

#[derive(Debug, Clone)]
pub struct DngMetadata {
    pub little_endian: bool,
    /// Full stored raw raster width/height before ActiveArea / DefaultCrop.
    pub raw_w: u32,
    pub raw_h: u32,
    /// Effective cropped rectangle inside `(raw_w, raw_h)`.
    pub crop_x: u32,
    pub crop_y: u32,
    pub crop_w: u32,
    pub crop_h: u32,
    pub bits_per_sample: u16,
    pub compression: DngCompression,
    pub layout: DataLayout,
    /// CFA pattern at origin of the FULL raw raster (before crop).
    pub raw_cfa: CfaPattern,
    /// CFA pattern at origin of the CROPPED image.
    pub crop_cfa: CfaPattern,
    /// 2x2 black level aligned to `crop_cfa` positions `(0,0),(1,0),(0,1),(1,1)`.
    pub black_level: [f32; 4],
    pub white_level: f32,
    pub linearization_table: Option<Vec<u16>>,
    pub color_matrix_1: Option<[f64; 9]>,
    pub color_matrix_2: Option<[f64; 9]>,
    pub camera_calibration_1: Option<[f64; 9]>,
    pub camera_calibration_2: Option<[f64; 9]>,
    pub forward_matrix_1: Option<[f64; 9]>,
    pub forward_matrix_2: Option<[f64; 9]>,
    pub illuminant_1: u16,
    pub illuminant_2: u16,
    pub as_shot_neutral: Option<[f64; 3]>,
    pub as_shot_white_xy: Option<[f64; 2]>,
    /// Optional 2D per-channel optical lens shading correction map (populated by `.mcraw`).
    pub lens_shading: Option<crate::color::LensShadingMap>,
}

#[derive(Debug, Clone, Copy)]
struct Reader<'a> {
    data: &'a [u8],
    le: bool,
}

impl<'a> Reader<'a> {
    fn u16(&self, off: usize) -> Result<u16> {
        let s = self
            .data
            .get(off..off + 2)
            .ok_or_else(|| EngineError::invalid("TIFF truncated reading u16"))?;
        Ok(if self.le {
            u16::from_le_bytes([s[0], s[1]])
        } else {
            u16::from_be_bytes([s[0], s[1]])
        })
    }

    fn u32(&self, off: usize) -> Result<u32> {
        let s = self
            .data
            .get(off..off + 4)
            .ok_or_else(|| EngineError::invalid("TIFF truncated reading u32"))?;
        Ok(if self.le {
            u32::from_le_bytes([s[0], s[1], s[2], s[3]])
        } else {
            u32::from_be_bytes([s[0], s[1], s[2], s[3]])
        })
    }

    fn i32(&self, off: usize) -> Result<i32> {
        Ok(self.u32(off)? as i32)
    }

    fn f32(&self, off: usize) -> Result<f32> {
        Ok(f32::from_bits(self.u32(off)?))
    }

    fn f64(&self, off: usize) -> Result<f64> {
        let s = self
            .data
            .get(off..off + 8)
            .ok_or_else(|| EngineError::invalid("TIFF truncated reading f64"))?;
        let arr: [u8; 8] = s.try_into().unwrap();
        Ok(if self.le {
            f64::from_le_bytes(arr)
        } else {
            f64::from_be_bytes(arr)
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct IfdEntry {
    tag: u16,
    typ: u16,
    count: u32,
    val_off: usize, // Byte offset into file where value bytes begin
}

fn type_size(typ: u16) -> Option<usize> {
    match typ {
        1 | 2 | 6 | 7 => Some(1),   // BYTE, ASCII, SBYTE, UNDEFINED
        3 | 8 => Some(2),           // SHORT, SSHORT
        4 | 9 | 11 | 13 => Some(4), // LONG, SLONG, FLOAT, IFD
        5 | 10 | 12 => Some(8),     // RATIONAL, SRATIONAL, DOUBLE
        _ => None,
    }
}

fn parse_ifd(r: Reader<'_>, ifd_off: usize) -> Result<(Vec<IfdEntry>, usize)> {
    let n = r.u16(ifd_off)? as usize;
    if n > MAX_IFD_ENTRIES {
        return Err(EngineError::invalid("TIFF IFD entry count exceeds limit"));
    }
    let entries_end = ifd_off
        .checked_add(2)
        .and_then(|v| v.checked_add(n * 12))
        .ok_or_else(|| EngineError::invalid("TIFF IFD offset overflow"))?;
    if entries_end + 4 > r.data.len() {
        return Err(EngineError::invalid("TIFF IFD truncated"));
    }
    let mut entries = Vec::with_capacity(n);
    for i in 0..n {
        let base = ifd_off + 2 + i * 12;
        let tag = r.u16(base)?;
        let typ = r.u16(base + 2)?;
        let count = r.u32(base + 4)?;
        let elem_sz = match type_size(typ) {
            Some(sz) => sz,
            None => continue,
        };
        let total_bytes = (count as usize)
            .checked_mul(elem_sz)
            .ok_or_else(|| EngineError::invalid("TIFF tag size overflow"))?;
        let val_off = if total_bytes <= 4 {
            base + 8
        } else {
            let off = r.u32(base + 8)? as usize;
            if off
                .checked_add(total_bytes)
                .map_or(true, |end| end > r.data.len())
            {
                return Err(EngineError::invalid(format!(
                    "TIFF tag {tag} value out of bounds"
                )));
            }
            off
        };
        entries.push(IfdEntry {
            tag,
            typ,
            count,
            val_off,
        });
    }
    let next_ifd = r.u32(entries_end)? as usize;
    Ok((entries, next_ifd))
}

fn read_u32_vec(r: Reader<'_>, e: IfdEntry) -> Result<Vec<u32>> {
    let n = e.count as usize;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let v = match e.typ {
            1 => r.data[e.val_off + i] as u32,
            3 => r.u16(e.val_off + i * 2)? as u32,
            4 | 13 => r.u32(e.val_off + i * 4)?,
            _ => {
                return Err(EngineError::invalid(format!(
                    "TIFF tag {} expected integer type, got {}",
                    e.tag, e.typ
                )))
            }
        };
        out.push(v);
    }
    Ok(out)
}

fn read_f64_vec(r: Reader<'_>, e: IfdEntry) -> Result<Vec<f64>> {
    let n = e.count as usize;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let v = match e.typ {
            1 => r.data[e.val_off + i] as f64,
            3 => r.u16(e.val_off + i * 2)? as f64,
            4 => r.u32(e.val_off + i * 4)? as f64,
            5 => {
                let num = r.u32(e.val_off + i * 8)? as f64;
                let den = r.u32(e.val_off + i * 8 + 4)? as f64;
                if den == 0.0 {
                    0.0
                } else {
                    num / den
                }
            }
            8 => (r.u16(e.val_off + i * 2)? as i16) as f64,
            9 => r.i32(e.val_off + i * 4)? as f64,
            10 => {
                let num = r.i32(e.val_off + i * 8)? as f64;
                let den = r.i32(e.val_off + i * 8 + 4)? as f64;
                if den == 0.0 {
                    0.0
                } else {
                    num / den
                }
            }
            11 => r.f32(e.val_off + i * 4)? as f64,
            12 => r.f64(e.val_off + i * 8)?,
            _ => {
                return Err(EngineError::invalid(format!(
                    "TIFF tag {} unsupported numeric type {}",
                    e.tag, e.typ
                )))
            }
        };
        out.push(v);
    }
    Ok(out)
}

fn find_tag(entries: &[IfdEntry], tag: u16) -> Option<IfdEntry> {
    entries.iter().copied().find(|e| e.tag == tag)
}

fn read_u32_first(r: Reader<'_>, entries: &[IfdEntry], tag: u16) -> Result<Option<u32>> {
    match find_tag(entries, tag) {
        Some(e) if e.count >= 1 => Ok(Some(read_u32_vec(r, IfdEntry { count: 1, ..e })?[0])),
        _ => Ok(None),
    }
}

fn read_matrix9(r: Reader<'_>, entries: &[IfdEntry], tag: u16) -> Result<Option<[f64; 9]>> {
    match find_tag(entries, tag) {
        Some(e) if e.count == 9 => {
            let v = read_f64_vec(r, e)?;
            let mut m = [0.0; 9];
            m.copy_from_slice(&v);
            Ok(Some(m))
        }
        Some(e) if e.count != 9 => Err(EngineError::unsupported(format!(
            "DNG matrix tag {tag} has {} elements (only 3-channel 3x3 supported)",
            e.count
        ))),
        _ => Ok(None),
    }
}

/// Parse a CinemaDNG file buffer into [`DngMetadata`].
///
/// Returns `EngineError::Unsupported` for valid DNG variants outside our fast path
/// (e.g. LinearRaw, baseline JPEG compression=8, non-2x2 CFA) so C++ can transparently
/// fall back to LibRaw.
///
/// Orientation handling: ProResForge's LibRaw pipeline (`dngzip.cpp`) reads
/// `LibRaw::imgdata.image` directly without `dcraw_make_mem_image()`, so output pixels
/// always remain in unrotated sensor orientation regardless of TIFF `Orientation`
/// (verified pixel-for-pixel against LibRaw 0.21.4 for Orientation 1/3/6/8).
pub fn parse_dng(data: &[u8]) -> Result<DngMetadata> {
    if data.len() < 8 {
        return Err(EngineError::invalid("DNG buffer smaller than 8 bytes"));
    }
    let le = match &data[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return Err(EngineError::invalid("Not a TIFF/DNG file (bad byte order)")),
    };
    let r = Reader { data, le };
    let magic = r.u16(2)?;
    if magic != 42 {
        return Err(EngineError::unsupported(format!(
            "Unsupported TIFF magic {magic} (BigTIFF/non-classic)"
        )));
    }
    let ifd0_off = r.u32(4)? as usize;
    let (ifd0, next_ifd) = parse_ifd(r, ifd0_off)?;

    // Gather candidate IFDs: IFD0, its SubIFDs, and top-level chained IFDs.
    let mut candidates: Vec<Vec<IfdEntry>> = Vec::new();
    candidates.push(ifd0.clone());

    if let Some(sub_e) = find_tag(&ifd0, TAG_SUB_IFDS) {
        let offs = read_u32_vec(r, sub_e)?;
        for off in offs.into_iter().take(MAX_SUBIFDS) {
            if let Ok((sub, _)) = parse_ifd(r, off as usize) {
                candidates.push(sub);
            }
        }
    }
    let mut cur_next = next_ifd;
    let mut chain_guard = 0;
    while cur_next != 0 && chain_guard < 8 {
        chain_guard += 1;
        if let Ok((ifd, nxt)) = parse_ifd(r, cur_next) {
            candidates.push(ifd);
            cur_next = nxt;
        } else {
            break;
        }
    }

    // Pick full-resolution CFA IFD: Photometric == 32803 and largest area (prefer NewSubfileType == 0).
    let mut best_idx: Option<usize> = None;
    let mut best_score: (u8, u64) = (0, 0);
    for (idx, entries) in candidates.iter().enumerate() {
        let photo = read_u32_first(r, entries, TAG_PHOTOMETRIC)?.unwrap_or(0);
        if photo != 32803 {
            continue;
        }
        let subfile = read_u32_first(r, entries, TAG_NEW_SUBFILE_TYPE)?.unwrap_or(0);
        let w = read_u32_first(r, entries, TAG_IMAGE_WIDTH)?.unwrap_or(0) as u64;
        let h = read_u32_first(r, entries, TAG_IMAGE_LENGTH)?.unwrap_or(0) as u64;
        let is_primary = if (subfile & 1) == 0 { 1 } else { 0 };
        let score = (is_primary, w * h);
        if best_idx.is_none() || score > best_score {
            best_idx = Some(idx);
            best_score = score;
        }
    }

    let raw_ifd = match best_idx {
        Some(i) => &candidates[i],
        None => {
            return Err(EngineError::unsupported(
                "No Bayer CFA (Photometric=32803) IFD found (e.g. LinearRaw)",
            ))
        }
    };

    // Note: Do NOT reject TIFF Orientation != 1 (Android/MotionCam sensors commonly tag
    // Orientation=6/3/8). ProResForge's LibRaw path reads `imgdata.image` directly without
    // rotating pixels, so keeping raw sensor orientation matches LibRaw 100% pixel-for-pixel.
    let raw_w = read_u32_first(r, raw_ifd, TAG_IMAGE_WIDTH)?
        .ok_or_else(|| EngineError::invalid("Missing ImageWidth"))?;
    let raw_h = read_u32_first(r, raw_ifd, TAG_IMAGE_LENGTH)?
        .ok_or_else(|| EngineError::invalid("Missing ImageLength"))?;
    if raw_w < 4 || raw_h < 4 || raw_w > MAX_DIM || raw_h > MAX_DIM {
        return Err(EngineError::invalid(format!(
            "Invalid DNG dimensions {raw_w}x{raw_h}"
        )));
    }

    let spp = read_u32_first(r, raw_ifd, TAG_SAMPLES_PER_PIXEL)?.unwrap_or(1);
    if spp != 1 {
        return Err(EngineError::unsupported(format!(
            "SamplesPerPixel={spp} unsupported on Bayer fast path"
        )));
    }

    let bps = read_u32_first(r, raw_ifd, TAG_BITS_PER_SAMPLE)?
        .ok_or_else(|| EngineError::invalid("Missing BitsPerSample"))? as u16;
    if !(8..=16).contains(&bps) {
        return Err(EngineError::unsupported(format!(
            "BitsPerSample={bps} unsupported"
        )));
    }

    let comp_val = read_u32_first(r, raw_ifd, TAG_COMPRESSION)?.unwrap_or(1);
    let compression = match comp_val {
        1 => DngCompression::Uncompressed,
        7 => DngCompression::LosslessJpeg,
        other => {
            return Err(EngineError::unsupported(format!(
                "Compression={other} unsupported (only 1=uncompressed, 7=LJpeg)"
            )))
        }
    };

    // CFA pattern (2x2 only).
    if let Some(dim_e) = find_tag(raw_ifd, TAG_CFA_REPEAT_DIM) {
        let dims = read_u32_vec(r, dim_e)?;
        if dims.len() != 2 || dims[0] != 2 || dims[1] != 2 {
            return Err(EngineError::unsupported(format!(
                "Non-2x2 CFARepeatPatternDim: {dims:?}"
            )));
        }
    }
    let cfa_e = find_tag(raw_ifd, TAG_CFA_PATTERN)
        .ok_or_else(|| EngineError::unsupported("Missing CFAPattern"))?;
    if cfa_e.count != 4 {
        return Err(EngineError::unsupported(format!(
            "CFAPattern count={} != 4",
            cfa_e.count
        )));
    }
    let cfa_bytes = r
        .data
        .get(cfa_e.val_off..cfa_e.val_off + 4)
        .ok_or_else(|| EngineError::invalid("Truncated CFAPattern"))?;
    let raw_cfa = CfaPattern([cfa_bytes[0], cfa_bytes[1], cfa_bytes[2], cfa_bytes[3]]);
    if !raw_cfa.is_valid_bayer() {
        return Err(EngineError::unsupported(format!(
            "Non-RGB 2x2 Bayer pattern {:?}",
            raw_cfa.0
        )));
    }

    // Strips or Tiles layout.
    let layout = if let (Some(toff_e), Some(tcnt_e)) = (
        find_tag(raw_ifd, TAG_TILE_OFFSETS),
        find_tag(raw_ifd, TAG_TILE_BYTE_COUNTS),
    ) {
        let tile_w = read_u32_first(r, raw_ifd, TAG_TILE_WIDTH)?
            .ok_or_else(|| EngineError::invalid("Missing TileWidth"))?;
        let tile_h = read_u32_first(r, raw_ifd, TAG_TILE_LENGTH)?
            .ok_or_else(|| EngineError::invalid("Missing TileLength"))?;
        let offsets = read_u32_vec(r, toff_e)?;
        let byte_counts = read_u32_vec(r, tcnt_e)?;
        if tile_w == 0 || tile_h == 0 || offsets.len() != byte_counts.len() || offsets.is_empty() {
            return Err(EngineError::invalid("Invalid TIFF tile geometry"));
        }
        DataLayout::Tiles {
            tile_w,
            tile_h,
            offsets,
            byte_counts,
        }
    } else if let (Some(soff_e), Some(scnt_e)) = (
        find_tag(raw_ifd, TAG_STRIP_OFFSETS),
        find_tag(raw_ifd, TAG_STRIP_BYTE_COUNTS),
    ) {
        let offsets = read_u32_vec(r, soff_e)?;
        let byte_counts = read_u32_vec(r, scnt_e)?;
        let rows_per_strip = read_u32_first(r, raw_ifd, TAG_ROWS_PER_STRIP)?.unwrap_or(raw_h);
        if rows_per_strip == 0 || offsets.len() != byte_counts.len() || offsets.is_empty() {
            return Err(EngineError::invalid("Invalid TIFF strip geometry"));
        }
        DataLayout::Strips {
            rows_per_strip,
            offsets,
            byte_counts,
        }
    } else {
        return Err(EngineError::invalid(
            "DNG has neither StripOffsets nor TileOffsets",
        ));
    };

    // ActiveArea crop (matches LibRaw `dcraw_process()` output dimensions; LibRaw keeps
    // DefaultCropOrigin/DefaultCropSize only in `raw_inset_crops` and does not crop pixels).
    let (mut active_x, mut active_y, mut active_w, mut active_h) = (0u32, 0u32, raw_w, raw_h);
    if let Some(aa_e) = find_tag(raw_ifd, TAG_ACTIVE_AREA) {
        let aa = read_u32_vec(r, aa_e)?;
        if aa.len() == 4 {
            let (top, left, bottom, right) = (aa[0], aa[1], aa[2], aa[3]);
            if top < bottom && left < right && bottom <= raw_h && right <= raw_w {
                active_x = left;
                active_y = top;
                active_w = right - left;
                active_h = bottom - top;
            }
        }
    }
    let crop_x = active_x;
    let crop_y = active_y;
    let crop_w = active_w;
    let crop_h = active_h;
    let crop_cfa = raw_cfa.shifted(crop_x, crop_y);

    // LinearizationTable.
    let linearization_table = if let Some(lt_e) = find_tag(raw_ifd, TAG_LINEARIZATION_TABLE) {
        let v = read_u32_vec(r, lt_e)?;
        if v.is_empty() || v.len() > 65536 {
            return Err(EngineError::invalid("Invalid LinearizationTable size"));
        }
        Some(
            v.into_iter()
                .map(|x| x.min(65535) as u16)
                .collect::<Vec<u16>>(),
        )
    } else {
        None
    };

    // BlackLevel (1 or 2x2 values, shifted to crop_x/crop_y relative to active_x/active_y).
    // Check raw_ifd first, then IFD0 fallback for non-standard DNG writers.
    let mut black_level = [0.0f32; 4];
    if let Some(bl_e) =
        find_tag(raw_ifd, TAG_BLACK_LEVEL).or_else(|| find_tag(&ifd0, TAG_BLACK_LEVEL))
    {
        let vals = read_f64_vec(r, bl_e)?;
        let (rep_r, rep_c) = if let Some(dim_e) = find_tag(raw_ifd, TAG_BLACK_LEVEL_REPEAT_DIM)
            .or_else(|| find_tag(&ifd0, TAG_BLACK_LEVEL_REPEAT_DIM))
        {
            let d = read_u32_vec(r, dim_e)?;
            if d.len() == 2 && d[0] >= 1 && d[1] >= 1 {
                (d[0] as usize, d[1] as usize)
            } else {
                (1, 1)
            }
        } else if vals.len() == 4 {
            (2, 2)
        } else {
            (1, 1)
        };
        if rep_r == 1 && rep_c == 1 && !vals.is_empty() {
            black_level = [vals[0] as f32; 4];
        } else if rep_r == 2 && rep_c == 2 && vals.len() >= 4 {
            // BlackLevelRepeatDim is aligned to ActiveArea origin.
            let dx = (crop_x.saturating_sub(active_x) & 1) as usize;
            let dy = (crop_y.saturating_sub(active_y) & 1) as usize;
            for oy in 0..2 {
                for ox in 0..2 {
                    let sy = (oy + dy) & 1;
                    let sx = (ox + dx) & 1;
                    black_level[(oy << 1) | ox] = vals[(sy << 1) | sx] as f32;
                }
            }
        } else if !vals.is_empty() {
            return Err(EngineError::unsupported(format!(
                "BlackLevelRepeatDim {rep_r}x{rep_c} unsupported"
            )));
        }
    }

    // WhiteLevel.
    let default_white = if let Some(ref lt) = linearization_table {
        lt.iter().copied().max().unwrap_or(65535) as f32
    } else {
        ((1u32 << bps) - 1) as f32
    };
    let white_level = if let Some(wl_e) =
        find_tag(raw_ifd, TAG_WHITE_LEVEL).or_else(|| find_tag(&ifd0, TAG_WHITE_LEVEL))
    {
        let v = read_f64_vec(r, wl_e)?;
        if !v.is_empty() && v[0] > 0.0 {
            v[0] as f32
        } else {
            default_white
        }
    } else {
        default_white
    };

    // Camera-level color metadata (check IFD0 first, then raw_ifd).
    let get_m9 = |tag: u16| -> Result<Option<[f64; 9]>> {
        if let Some(m) = read_matrix9(r, &ifd0, tag)? {
            return Ok(Some(m));
        }
        read_matrix9(r, raw_ifd, tag)
    };
    let color_matrix_1 = get_m9(TAG_COLOR_MATRIX_1)?;
    let color_matrix_2 = get_m9(TAG_COLOR_MATRIX_2)?;
    let camera_calibration_1 = get_m9(TAG_CAMERA_CALIBRATION_1)?;
    let camera_calibration_2 = get_m9(TAG_CAMERA_CALIBRATION_2)?;
    let forward_matrix_1 = get_m9(TAG_FORWARD_MATRIX_1)?;
    let forward_matrix_2 = get_m9(TAG_FORWARD_MATRIX_2)?;

    let illuminant_1 = read_u32_first(r, &ifd0, TAG_CALIBRATION_ILLUMINANT_1)?
        .or(read_u32_first(r, raw_ifd, TAG_CALIBRATION_ILLUMINANT_1)?)
        .unwrap_or(21) as u16; // 21 = D65
    let illuminant_2 = read_u32_first(r, &ifd0, TAG_CALIBRATION_ILLUMINANT_2)?
        .or(read_u32_first(r, raw_ifd, TAG_CALIBRATION_ILLUMINANT_2)?)
        .unwrap_or(0) as u16;

    let as_shot_neutral = find_tag(&ifd0, TAG_AS_SHOT_NEUTRAL)
        .or_else(|| find_tag(raw_ifd, TAG_AS_SHOT_NEUTRAL))
        .map(|e| read_f64_vec(r, e))
        .transpose()?
        .and_then(|v| {
            if v.len() >= 3 && v[0] > 0.0 && v[1] > 0.0 && v[2] > 0.0 {
                Some([v[0], v[1], v[2]])
            } else {
                None
            }
        });

    let as_shot_white_xy = find_tag(&ifd0, TAG_AS_SHOT_WHITE_XY)
        .or_else(|| find_tag(raw_ifd, TAG_AS_SHOT_WHITE_XY))
        .map(|e| read_f64_vec(r, e))
        .transpose()?
        .and_then(|v| {
            if v.len() >= 2 && v[0] > 0.0 && v[1] > 0.0 {
                Some([v[0], v[1]])
            } else {
                None
            }
        });

    Ok(DngMetadata {
        little_endian: le,
        raw_w,
        raw_h,
        crop_x,
        crop_y,
        crop_w,
        crop_h,
        bits_per_sample: bps,
        compression,
        layout,
        raw_cfa,
        crop_cfa,
        black_level,
        white_level,
        linearization_table,
        color_matrix_1,
        color_matrix_2,
        camera_calibration_1,
        camera_calibration_2,
        forward_matrix_1,
        forward_matrix_2,
        illuminant_1,
        illuminant_2,
        as_shot_neutral,
        as_shot_white_xy,
        lens_shading: None,
    })
}
