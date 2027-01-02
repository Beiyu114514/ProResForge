//! Zero-copy TIFF / CinemaDNG IFD metadata parser.
//!
//! Supports Little-Endian (`II`) and Big-Endian (`MM`) classic TIFF/DNG files,
//! walking IFD0 + `SubIFDs` to locate the full-resolution Bayer CFA image
//! (`NewSubfileType == 0`, `PhotometricInterpretation == 32803`) while merging
//! camera-level DNG tags (`ColorMatrix1/2`, `AsShotNeutral`, `ForwardMatrix1/2`,
//! etc.) from IFD0.

use crate::error::{EngineError, Result};

pub(crate) const MAX_DIM: u32 = 16_384;
/// Maximum decoded raw sample buffer budget (`256 Mi` `u16` samples = 512 MiB, matching
/// the 512 MiB container cap in `dngzip.rs` and `mcraw.rs`). Covers 16384x16384 Bayer and
/// up to ~85 MP 3-channel LinearRaw while preventing ~1.6 GiB OOM aborts from crafted headers.
pub(crate) const MAX_RAW_SAMPLES: usize = 256 * 1024 * 1024;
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
const TAG_PLANAR_CONFIGURATION: u16 = 284;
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
pub enum RawPhotometric {
    /// Standard 2x2 Bayer Color Filter Array (`PhotometricInterpretation = 32803`, `SamplesPerPixel = 1`).
    BayerCfa,
    /// Demosaiced linear RGB or monochrome RAW (`PhotometricInterpretation = 34892`,
    /// `SamplesPerPixel = 3` or `1`, e.g. Apple ProRAW / Samsung Expert RAW / Pixel DNG).
    LinearRaw,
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
    pub photometric: RawPhotometric,
    pub samples_per_pixel: u16,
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
    /// CFA pattern at origin of the FULL raw raster (before crop; dummy for LinearRaw).
    pub raw_cfa: CfaPattern,
    /// CFA pattern at origin of the CROPPED image (dummy for LinearRaw).
    pub crop_cfa: CfaPattern,
    /// For Bayer CFA: 2x2 black level aligned to `crop_cfa` positions `(0,0),(1,0),(0,1),(1,1)`.
    /// For LinearRaw: per-channel black level `[R, G, B, 0.0]`.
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

impl DngMetadata {
    #[inline]
    pub fn is_linear_raw(&self) -> bool {
        self.photometric == RawPhotometric::LinearRaw
    }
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
        .and_then(|v| v.checked_add(n.checked_mul(12)?))
        .ok_or_else(|| EngineError::invalid("TIFF IFD offset overflow"))?;
    if entries_end
        .checked_add(4)
        .map_or(true, |end| end > r.data.len())
    {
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

const MAX_TIFF_STRIP_OR_TILE_COUNT: usize = 262_144;
const MAX_LINEARIZATION_COUNT: usize = 65_536;
const MAX_COLOR_LEVEL_COUNT: usize = 256;

fn read_u32_vec(r: Reader<'_>, e: IfdEntry, max_count: usize) -> Result<Vec<u32>> {
    let n = e.count as usize;
    if n > max_count {
        return Err(EngineError::invalid(format!(
            "TIFF tag {} count {} exceeds limit {}",
            e.tag, n, max_count
        )));
    }
    let mut out = Vec::new();
    out.try_reserve_exact(n)
        .map_err(|_| EngineError::nomem("Out of memory reading TIFF u32 tag"))?;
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

fn read_f64_vec(r: Reader<'_>, e: IfdEntry, max_count: usize) -> Result<Vec<f64>> {
    let n = e.count as usize;
    if n > max_count {
        return Err(EngineError::invalid(format!(
            "TIFF tag {} count {} exceeds limit {}",
            e.tag, n, max_count
        )));
    }
    let mut out = Vec::new();
    out.try_reserve_exact(n)
        .map_err(|_| EngineError::nomem("Out of memory reading TIFF f64 tag"))?;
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
        if !v.is_finite() {
            return Err(EngineError::invalid(format!(
                "TIFF tag {} contains non-finite value",
                e.tag
            )));
        }
        out.push(v);
    }
    Ok(out)
}

fn find_tag(entries: &[IfdEntry], tag: u16) -> Option<IfdEntry> {
    entries.iter().copied().find(|e| e.tag == tag)
}

fn read_u32_first(r: Reader<'_>, entries: &[IfdEntry], tag: u16) -> Result<Option<u32>> {
    match find_tag(entries, tag) {
        Some(e) if e.count >= 1 => Ok(Some(read_u32_vec(r, IfdEntry { count: 1, ..e }, 1)?[0])),
        _ => Ok(None),
    }
}

fn read_matrix9(r: Reader<'_>, entries: &[IfdEntry], tag: u16) -> Result<Option<[f64; 9]>> {
    match find_tag(entries, tag) {
        Some(e) if e.count == 9 => {
            let v = read_f64_vec(r, e, 9)?;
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

/// Parse a CinemaDNG / LinearRaw DNG file buffer into [`DngMetadata`].
///
/// Supports both Bayer CFA (`Photometric = 32803`) and demosaiced LinearRaw
/// (`Photometric = 34892`, 3-channel RGB or 1-channel mono — e.g. Apple ProRAW,
/// Samsung Pro / Expert RAW Lossless JPEG) with Uncompressed (`Compression = 1`) or
/// Lossless JPEG (`Compression = 7`). Returns `EngineError::Unsupported` for unsupported
/// compressions such as DNG 1.7 JPEG XL (`Compression = 52546`) or baseline lossy JPEG.
///
/// Orientation handling: output pixels always remain in unrotated sensor orientation
/// regardless of TIFF `Orientation` (matching ProResForge's CinemaDNG contract).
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
        let offs = read_u32_vec(r, sub_e, MAX_SUBIFDS)?;
        for off in offs {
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

    // Pick full-resolution RAW IFD: Photometric == 32803 (Bayer CFA) or 34892 (LinearRaw),
    // preferring primary full-resolution subfile (NewSubfileType bit 0 == 0) and largest area.
    let mut best_idx: Option<(usize, RawPhotometric)> = None;
    let mut best_score: (u8, u64) = (0, 0);
    for (idx, entries) in candidates.iter().enumerate() {
        let photo = read_u32_first(r, entries, TAG_PHOTOMETRIC)?.unwrap_or(0);
        let kind = match photo {
            32803 => RawPhotometric::BayerCfa,
            34892 => RawPhotometric::LinearRaw,
            _ => continue,
        };
        let subfile = read_u32_first(r, entries, TAG_NEW_SUBFILE_TYPE)?.unwrap_or(0);
        let w = read_u32_first(r, entries, TAG_IMAGE_WIDTH)?.unwrap_or(0) as u64;
        let h = read_u32_first(r, entries, TAG_IMAGE_LENGTH)?.unwrap_or(0) as u64;
        let is_primary = if (subfile & 1) == 0 { 1 } else { 0 };
        let score = (is_primary, w * h);
        if best_idx.is_none() || score > best_score {
            best_idx = Some((idx, kind));
            best_score = score;
        }
    }

    let (raw_ifd, photometric) = match best_idx {
        Some((i, kind)) => (&candidates[i], kind),
        None => {
            return Err(EngineError::unsupported(
                "No Bayer CFA (32803) or LinearRaw (34892) IFD found",
            ))
        }
    };

    // Note: Do NOT reject TIFF Orientation != 1 (Android/MotionCam sensors commonly tag
    // Orientation=6/3/8). Keeping unrotated sensor orientation preserves exact frame dimensions.
    let raw_w = read_u32_first(r, raw_ifd, TAG_IMAGE_WIDTH)?
        .ok_or_else(|| EngineError::invalid("Missing ImageWidth"))?;
    let raw_h = read_u32_first(r, raw_ifd, TAG_IMAGE_LENGTH)?
        .ok_or_else(|| EngineError::invalid("Missing ImageLength"))?;
    if raw_w < 4 || raw_h < 4 || raw_w > MAX_DIM || raw_h > MAX_DIM {
        return Err(EngineError::invalid(format!(
            "Invalid DNG dimensions {raw_w}x{raw_h}"
        )));
    }

    let spp_u32 = read_u32_first(r, raw_ifd, TAG_SAMPLES_PER_PIXEL)?.unwrap_or(1);
    match photometric {
        RawPhotometric::BayerCfa => {
            if spp_u32 != 1 {
                return Err(EngineError::unsupported(format!(
                    "SamplesPerPixel={spp_u32} unsupported for Bayer CFA"
                )));
            }
        }
        RawPhotometric::LinearRaw => {
            if spp_u32 != 3 && spp_u32 != 1 {
                return Err(EngineError::unsupported(format!(
                    "LinearRaw SamplesPerPixel={spp_u32} unsupported (only 3-channel RGB or 1-channel mono)"
                )));
            }
            let planar = read_u32_first(r, raw_ifd, TAG_PLANAR_CONFIGURATION)?.unwrap_or(1);
            if planar != 1 {
                return Err(EngineError::unsupported(format!(
                    "LinearRaw PlanarConfiguration={planar} unsupported (only chunky=1)"
                )));
            }
        }
    }
    let spp = spp_u32 as u16;

    let bps_e = find_tag(raw_ifd, TAG_BITS_PER_SAMPLE)
        .ok_or_else(|| EngineError::invalid("Missing BitsPerSample"))?;
    let bps_vec = read_u32_vec(r, bps_e, 16)?;
    if bps_vec.is_empty() {
        return Err(EngineError::invalid("Empty BitsPerSample"));
    }
    let bps_u32 = bps_vec[0];
    if !(8..=16).contains(&bps_u32) {
        return Err(EngineError::unsupported(format!(
            "BitsPerSample={bps_u32} unsupported"
        )));
    }
    if bps_vec.iter().any(|&b| b != bps_u32) {
        return Err(EngineError::unsupported(format!(
            "Non-uniform BitsPerSample {bps_vec:?} unsupported"
        )));
    }
    let bps = bps_u32 as u16;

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

    // CFA pattern (required for Bayer CFA 2x2; unused for LinearRaw).
    let raw_cfa = if photometric == RawPhotometric::BayerCfa {
        if let Some(dim_e) = find_tag(raw_ifd, TAG_CFA_REPEAT_DIM) {
            let dims = read_u32_vec(r, dim_e, 2)?;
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
        let cfa = CfaPattern([cfa_bytes[0], cfa_bytes[1], cfa_bytes[2], cfa_bytes[3]]);
        if !cfa.is_valid_bayer() {
            return Err(EngineError::unsupported(format!(
                "Non-RGB 2x2 Bayer pattern {:?}",
                cfa.0
            )));
        }
        cfa
    } else {
        CfaPattern::RGGB
    };

    // Strips or Tiles layout.
    let layout = if let (Some(toff_e), Some(tcnt_e)) = (
        find_tag(raw_ifd, TAG_TILE_OFFSETS),
        find_tag(raw_ifd, TAG_TILE_BYTE_COUNTS),
    ) {
        let tile_w = read_u32_first(r, raw_ifd, TAG_TILE_WIDTH)?
            .ok_or_else(|| EngineError::invalid("Missing TileWidth"))?;
        let tile_h = read_u32_first(r, raw_ifd, TAG_TILE_LENGTH)?
            .ok_or_else(|| EngineError::invalid("Missing TileLength"))?;
        let offsets = read_u32_vec(r, toff_e, MAX_TIFF_STRIP_OR_TILE_COUNT)?;
        let byte_counts = read_u32_vec(r, tcnt_e, MAX_TIFF_STRIP_OR_TILE_COUNT)?;
        if tile_w == 0
            || tile_h == 0
            || tile_w > MAX_DIM
            || tile_h > MAX_DIM
            || offsets.len() != byte_counts.len()
            || offsets.is_empty()
        {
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
        let offsets = read_u32_vec(r, soff_e, MAX_TIFF_STRIP_OR_TILE_COUNT)?;
        let byte_counts = read_u32_vec(r, scnt_e, MAX_TIFF_STRIP_OR_TILE_COUNT)?;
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
        let aa = read_u32_vec(r, aa_e, 4)?;
        if aa.len() == 4 {
            let (top, left, bottom, right) = (aa[0], aa[1], aa[2], aa[3]);
            if top < bottom
                && left < right
                && bottom <= raw_h
                && right <= raw_w
                && (right - left) >= 2
                && (bottom - top) >= 2
            {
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
        let v = read_u32_vec(r, lt_e, MAX_LINEARIZATION_COUNT)?;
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

    // BlackLevel:
    // * Bayer CFA: 1 or 2x2 values aligned to crop_cfa positions.
    // * LinearRaw: 1 value (broadcast), 3 per-channel values [R, G, B], or multi-cell
    //   BlackLevelRepeatDim * SamplesPerPixel (e.g. Samsung S24U/S25U 2x2x3 = 12 values).
    let mut black_level = [0.0f32; 4];
    if let Some(bl_e) =
        find_tag(raw_ifd, TAG_BLACK_LEVEL).or_else(|| find_tag(&ifd0, TAG_BLACK_LEVEL))
    {
        let vals = read_f64_vec(r, bl_e, MAX_COLOR_LEVEL_COUNT)?;
        if photometric == RawPhotometric::LinearRaw {
            if spp == 1 {
                if !vals.is_empty() {
                    let avg = (vals.iter().sum::<f64>() / vals.len() as f64) as f32;
                    black_level = [avg, avg, avg, 0.0];
                }
            } else if vals.len() >= 3 && vals.len() % 3 == 0 {
                let cells = (vals.len() / 3) as f64;
                let mut sums = [0.0f64; 3];
                for chunk in vals.chunks_exact(3) {
                    sums[0] += chunk[0];
                    sums[1] += chunk[1];
                    sums[2] += chunk[2];
                }
                black_level = [
                    (sums[0] / cells) as f32,
                    (sums[1] / cells) as f32,
                    (sums[2] / cells) as f32,
                    0.0,
                ];
            } else if vals.len() >= 3 {
                black_level = [vals[0] as f32, vals[1] as f32, vals[2] as f32, 0.0];
            } else if !vals.is_empty() {
                let b = vals[0] as f32;
                black_level = [b, b, b, 0.0];
            }
        } else {
            let (rep_r, rep_c) = if let Some(dim_e) = find_tag(raw_ifd, TAG_BLACK_LEVEL_REPEAT_DIM)
                .or_else(|| find_tag(&ifd0, TAG_BLACK_LEVEL_REPEAT_DIM))
            {
                let d = read_u32_vec(r, dim_e, 2)?;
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
        let v = read_f64_vec(r, wl_e, 16)?;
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
        .map(|e| read_f64_vec(r, e, 16))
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
        .map(|e| read_f64_vec(r, e, 4))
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
        photometric,
        samples_per_pixel: spp,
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

/// Validate that every active strip/tile byte range referenced by `meta` lies completely
/// inside `data` and carries a plausible payload header (e.g. LJpeg SOI `0xFFD8` or full
/// uncompressed row bytes). Used by header-only probes (`nativeInfo` / `probe`) so truncated
/// half-frames are rejected immediately without unpacking pixels.
pub fn validate_dng_payload(data: &[u8], meta: &DngMetadata) -> Result<()> {
    let raw_w = meta.raw_w as usize;
    let raw_h = meta.raw_h as usize;
    let spp = meta.samples_per_pixel as usize;
    let raw_samples = raw_w
        .checked_mul(raw_h)
        .and_then(|v| v.checked_mul(spp))
        .ok_or_else(|| EngineError::nomem("DNG raw sample count overflow"))?;
    if raw_samples > MAX_RAW_SAMPLES {
        return Err(EngineError::nomem(format!(
            "DNG raw sample buffer ({raw_w}x{raw_h}x{spp}) exceeds 512 MiB limit"
        )));
    }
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
            let spp = meta.samples_per_pixel as usize;
            let row_bits = raw_w
                .checked_mul(spp)
                .and_then(|v| v.checked_mul(meta.bits_per_sample as usize))
                .ok_or_else(|| EngineError::invalid("Strip row size overflow"))?;
            let row_bytes = row_bits.div_ceil(8);
            for s in 0..need_strips {
                let y0 = s * rps;
                let sh = rps.min(raw_h - y0);
                let off = offsets[s] as usize;
                let cnt = byte_counts[s] as usize;
                let end = off
                    .checked_add(cnt)
                    .ok_or_else(|| EngineError::invalid("Strip offset overflow"))?;
                let src = data
                    .get(off..end)
                    .ok_or_else(|| EngineError::invalid("Strip data truncated / out of bounds"))?;
                match meta.compression {
                    DngCompression::Uncompressed => {
                        let need = sh
                            .checked_mul(row_bytes)
                            .ok_or_else(|| EngineError::invalid("Strip size overflow"))?;
                        if src.len() < need {
                            return Err(EngineError::invalid("Uncompressed strip truncated"));
                        }
                    }
                    DngCompression::LosslessJpeg => {
                        if src.len() < 4 || src[0] != 0xFF || src[1] != 0xD8 {
                            return Err(EngineError::invalid("LJpeg strip missing SOI (0xFFD8)"));
                        }
                    }
                }
            }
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
            let spp = meta.samples_per_pixel as usize;
            let tile_row_bits = tw
                .checked_mul(spp)
                .and_then(|v| v.checked_mul(meta.bits_per_sample as usize))
                .ok_or_else(|| EngineError::invalid("Tile row size overflow"))?;
            let tile_row_bytes = tile_row_bits.div_ceil(8);
            for ty in 0..tiles_y {
                let bh = th.min(raw_h - ty * th);
                for tx in 0..tiles_x {
                    let tid = ty * tiles_x + tx;
                    let off = offsets[tid] as usize;
                    let cnt = byte_counts[tid] as usize;
                    let end = off
                        .checked_add(cnt)
                        .ok_or_else(|| EngineError::invalid("Tile offset overflow"))?;
                    let src = data.get(off..end).ok_or_else(|| {
                        EngineError::invalid("Tile data truncated / out of bounds")
                    })?;
                    match meta.compression {
                        DngCompression::Uncompressed => {
                            let need = bh
                                .checked_mul(tile_row_bytes)
                                .ok_or_else(|| EngineError::invalid("Tile size overflow"))?;
                            if src.len() < need {
                                return Err(EngineError::invalid("Uncompressed tile truncated"));
                            }
                        }
                        DngCompression::LosslessJpeg => {
                            if src.len() < 4 || src[0] != 0xFF || src[1] != 0xD8 {
                                return Err(EngineError::invalid(
                                    "LJpeg tile missing SOI (0xFFD8)",
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}
