//! MotionCam `.mcraw` container reader (`pread64` / `FileExt::read_at` random access).
//!
//! Reads MotionCam Pro container v3 (`"MOTION "\x03`) directly from an Android SAF file
//! descriptor (without taking ownership of the fd) or from a filesystem path:
//! - Container metadata JSON (matrices, black/white level, CFA, audio format)
//! - Tail `BufferIndex` (`0x8A905612`) sorted by nanosecond timestamp
//! - Embedded `AUDIO_INDEX` (`AUDIO_DATA` int16 PCM & `AUDIO_DATA_F32` float32 PCM)
//!   synthesized into a timestamp-aligned in-memory RIFF/WAV buffer
//! - Thread-safe concurrent `read_frame_blob_into()` for multi-threaded prefetch queues
//! - Direct `DngMetadata` synthesis feeding straight into `StripFusedSession` (zero DNG/TIFF).

use crate::color::LensShadingMap;
use crate::error::{EngineError, Result};
use crate::ljpeg::try_resize_u16;
use crate::mcraw_codec::{
    decode_mcraw_type6_legacy, decode_mcraw_type7, decode_mcraw_uncompressed,
    validate_mcraw_payload, MOTIONCAM_COMPRESSION_CURRENT, MOTIONCAM_COMPRESSION_LEGACY,
};
use crate::mcraw_json::{parse_json, JsonValue};
use crate::tiff_dng::{CfaPattern, DataLayout, DngCompression, DngMetadata};
use std::fs::File;
use std::mem::ManuallyDrop;
use std::os::unix::fs::FileExt;
use std::os::unix::io::{FromRawFd, RawFd};
use std::path::Path;

const CONTAINER_ID: &[u8; 7] = b"MOTION ";
const CONTAINER_VERSION: u8 = 3;
const INDEX_MAGIC: i32 = 0x8A905612u32 as i32;

const TYPE_BUFFER_INDEX: u32 = 0;
const TYPE_BUFFER: u32 = 2;
const TYPE_METADATA: u32 = 3;
const TYPE_AUDIO_INDEX: u32 = 4;
const TYPE_AUDIO_DATA: u32 = 5;
const TYPE_AUDIO_DATA_METADATA: u32 = 6;
const TYPE_AUDIO_DATA_F32: u32 = 7;
const TYPE_GYRO_INDEX: u32 = 8;
const TYPE_GYRO_DATA: u32 = 9;
const TYPE_OIS_INDEX: u32 = 10;
const TYPE_OIS_DATA: u32 = 11;
const TYPE_ACCEL_INDEX: u32 = 12;
const TYPE_ACCEL_DATA: u32 = 13;

const MAX_JSON_BYTES: usize = 4 * 1024 * 1024;
const MAX_FRAME_BYTES: usize = 128 * 1024 * 1024;
const MAX_AUDIO_WAV_BYTES: usize = 512 * 1024 * 1024;

fn try_alloc_zeroed_bytes(len: usize) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(len)
        .map_err(|_| EngineError::nomem("Out of memory allocating mcraw buffer"))?;
    buf.resize(len, 0);
    Ok(buf)
}

/// Check whether a file header starts with the MotionCam `.mcraw` v3 magic (`"MOTION "\x03`).
#[inline]
pub fn is_mcraw_magic(magic: &[u8]) -> bool {
    magic.len() >= 8 && &magic[..7] == CONTAINER_ID && magic[7] == CONTAINER_VERSION
}

#[derive(Debug, Clone, Copy)]
pub struct BufferOffset {
    pub offset: u64,
    pub timestamp_ns: i64,
}

#[derive(Debug, Clone)]
pub struct McrawContainerMeta {
    pub cfa: CfaPattern,
    pub black_level: [f32; 4],
    pub white_level: f32,
    pub color_matrix_1: Option<[f64; 9]>,
    pub color_matrix_2: Option<[f64; 9]>,
    pub calibration_matrix_1: Option<[f64; 9]>,
    pub calibration_matrix_2: Option<[f64; 9]>,
    pub forward_matrix_1: Option<[f64; 9]>,
    pub forward_matrix_2: Option<[f64; 9]>,
    pub illuminant_1: u16,
    pub illuminant_2: u16,
    pub audio_sample_rate: u32,
    pub audio_channels: u16,
    pub disable_shading_map: bool,
}

#[derive(Debug, Clone)]
pub struct McrawFrameMeta {
    pub width: u32,
    pub height: u32,
    pub original_width: u32,
    pub original_height: u32,
    pub row_stride: u32,
    pub is_compressed: bool,
    pub compression_type: u32,
    pub pixel_format: String,
    pub as_shot_neutral: Option<[f64; 3]>,
    pub dynamic_black_level: Option<[f32; 4]>,
    pub dynamic_white_level: Option<f32>,
    pub lens_shading_raw: Option<(usize, usize, [Vec<f32>; 4])>,
    pub timestamp_ns: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct McrawProbeInfo {
    pub width: u32,
    pub height: u32,
    pub nb_frames: u64,
    pub duration_us: i64,
    pub fps_num: u32,
    pub fps_den: u32,
    pub has_audio: bool,
    pub audio_sample_rate: u32,
    pub audio_channels: u16,
    pub audio_is_float: bool,
}

enum FdSource {
    Owned(File),
    /// Borrowed POSIX fd whose lifecycle is owned by the C++ caller (`FdGuard`).
    Borrowed(ManuallyDrop<File>),
}

impl FdSource {
    #[inline]
    fn as_file(&self) -> &File {
        match self {
            FdSource::Owned(f) => f,
            FdSource::Borrowed(f) => f,
        }
    }
}

/// Thread-safe random-access MotionCam `.mcraw` container reader.
///
/// Uses `FileExt::read_at` (`pread64` on Linux/Android) exclusively, so concurrent worker threads
/// can call [`read_frame_blob_into`](Self::read_frame_blob_into) without locking or mutating the
/// OS file offset.
pub struct McrawReader {
    source: FdSource,
    file_len: u64,
    pub container: McrawContainerMeta,
    pub frames: Vec<BufferOffset>,
    pub audio_offsets: Vec<BufferOffset>,
    pub audio_start_ts_ms: i64,
    pub audio_is_float: bool,
    pub probe: McrawProbeInfo,
}

impl McrawReader {
    /// Open a `.mcraw` file from a filesystem path (owned `File`).
    pub fn open_path(path: &Path) -> Result<Self> {
        let file = File::open(path)
            .map_err(|e| EngineError::invalid(format!("mcraw open {:?} failed: {e}", path)))?;
        let file_len = file
            .metadata()
            .map_err(|e| EngineError::invalid(format!("mcraw stat failed: {e}")))?
            .len();
        Self::init(FdSource::Owned(file), file_len)
    }

    /// Open a `.mcraw` container from a borrowed POSIX `fd` (e.g. Android SAF `detachFd`).
    ///
    /// # Safety
    /// Caller guarantees `fd` is a valid, open, readable, seekable file descriptor that remains
    /// open for the entire lifetime of the returned `McrawReader`. `McrawReader` will NOT close `fd`.
    pub unsafe fn open_borrowed_fd(fd: RawFd, file_len: u64) -> Result<Self> {
        if fd < 0 {
            return Err(EngineError::invalid("mcraw borrowed fd < 0"));
        }
        let file = ManuallyDrop::new(File::from_raw_fd(fd));
        let resolved_len = if file_len > 0 {
            file_len
        } else {
            file.metadata()
                .map_err(|e| EngineError::invalid(format!("mcraw fstat failed: {e}")))?
                .len()
        };
        Self::init(FdSource::Borrowed(file), resolved_len)
    }

    fn check_file_range(&self, offset: u64, len: u64) -> Result<()> {
        if offset
            .checked_add(len)
            .map_or(true, |end| end > self.file_len)
        {
            return Err(EngineError::invalid(format!(
                "mcraw read out of bounds: off={offset} len={len} file_len={}",
                self.file_len
            )));
        }
        Ok(())
    }

    fn read_exact_at(&self, mut offset: u64, mut buf: &mut [u8]) -> Result<()> {
        self.check_file_range(offset, buf.len() as u64)?;
        let file = self.source.as_file();
        while !buf.is_empty() {
            match file.read_at(buf, offset) {
                Ok(0) => {
                    return Err(EngineError::invalid(format!(
                        "mcraw unexpected EOF at offset {offset}"
                    )))
                }
                Ok(n) => {
                    offset += n as u64;
                    buf = &mut buf[n..];
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    return Err(EngineError::invalid(format!(
                        "mcraw pread failed at offset {offset}: {e}"
                    )))
                }
            }
        }
        Ok(())
    }

    fn read_item_header(&self, offset: u64) -> Result<(u32, u32)> {
        let mut hdr = [0u8; 8];
        self.read_exact_at(offset, &mut hdr)?;
        let item_type = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let item_size = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
        Ok((item_type, item_size))
    }

    fn init(source: FdSource, file_len: u64) -> Result<Self> {
        if file_len < 32 {
            return Err(EngineError::invalid("mcraw file too small (< 32 bytes)"));
        }
        let mut reader = Self {
            source,
            file_len,
            container: McrawContainerMeta {
                cfa: CfaPattern::RGGB,
                black_level: [0.0; 4],
                white_level: 1023.0,
                color_matrix_1: None,
                color_matrix_2: None,
                calibration_matrix_1: None,
                calibration_matrix_2: None,
                forward_matrix_1: None,
                forward_matrix_2: None,
                illuminant_1: 21,
                illuminant_2: 17,
                audio_sample_rate: 0,
                audio_channels: 0,
                disable_shading_map: false,
            },
            frames: Vec::new(),
            audio_offsets: Vec::new(),
            audio_start_ts_ms: 0,
            audio_is_float: false,
            probe: McrawProbeInfo {
                width: 0,
                height: 0,
                nb_frames: 0,
                duration_us: 0,
                fps_num: 0,
                fps_den: 0,
                has_audio: false,
                audio_sample_rate: 0,
                audio_channels: 0,
                audio_is_float: false,
            },
        };

        // 1. Validate 8-byte header.
        let mut hdr = [0u8; 8];
        reader.read_exact_at(0, &mut hdr)?;
        if &hdr[..7] != CONTAINER_ID {
            return Err(EngineError::invalid("mcraw invalid header magic"));
        }
        if hdr[7] != CONTAINER_VERSION {
            return Err(EngineError::unsupported(format!(
                "mcraw unsupported container version {} (expected {})",
                hdr[7], CONTAINER_VERSION
            )));
        }

        // 2. Read container metadata JSON item at offset 8.
        let (meta_type, meta_size) = reader.read_item_header(8)?;
        if meta_type != TYPE_METADATA {
            return Err(EngineError::invalid(format!(
                "mcraw expected container METADATA item, got type {meta_type}"
            )));
        }
        if meta_size as usize > MAX_JSON_BYTES {
            return Err(EngineError::invalid("mcraw container metadata too large"));
        }
        reader.check_file_range(16, meta_size as u64)?;
        let mut meta_bytes = try_alloc_zeroed_bytes(meta_size as usize)?;
        reader.read_exact_at(16, &mut meta_bytes)?;
        let meta_json = parse_json(&meta_bytes)?;
        reader.container = parse_container_meta(&meta_json)?;
        let buffer_start_offset = 16u64 + meta_size as u64;

        // 3. Read tail 24-byte BufferIndex item.
        let tail_off = file_len - 24;
        let (idx_type, _idx_item_size) = reader.read_item_header(tail_off)?;
        if idx_type != TYPE_BUFFER_INDEX {
            return Err(EngineError::invalid(format!(
                "mcraw missing tail BUFFER_INDEX (got type {idx_type})"
            )));
        }
        let mut idx_raw = [0u8; 16];
        reader.read_exact_at(tail_off + 8, &mut idx_raw)?;
        let magic = i32::from_le_bytes([idx_raw[0], idx_raw[1], idx_raw[2], idx_raw[3]]);
        let num_offsets = i32::from_le_bytes([idx_raw[4], idx_raw[5], idx_raw[6], idx_raw[7]]);
        let index_data_off = i64::from_le_bytes([
            idx_raw[8],
            idx_raw[9],
            idx_raw[10],
            idx_raw[11],
            idx_raw[12],
            idx_raw[13],
            idx_raw[14],
            idx_raw[15],
        ]);
        if magic != INDEX_MAGIC {
            return Err(EngineError::invalid("mcraw corrupted tail index magic"));
        }
        if num_offsets < 0 || index_data_off < 0 {
            return Err(EngineError::invalid("mcraw negative index offset or count"));
        }
        let nframes = num_offsets as usize;
        if nframes == 0 {
            return Err(EngineError::invalid("mcraw container has 0 frames"));
        }
        if nframes > 10_000_000 {
            return Err(EngineError::invalid("mcraw frame count unreasonable"));
        }
        let idx_bytes_len = nframes
            .checked_mul(16)
            .ok_or_else(|| EngineError::invalid("mcraw index table size overflow"))?;
        reader.check_file_range(index_data_off as u64, idx_bytes_len as u64)?;
        let mut offsets_raw = try_alloc_zeroed_bytes(idx_bytes_len)?;
        reader.read_exact_at(index_data_off as u64, &mut offsets_raw)?;

        let mut frames = Vec::new();
        frames
            .try_reserve_exact(nframes)
            .map_err(|_| EngineError::nomem("Out of memory allocating mcraw frame index"))?;
        let mut max_frame_off = buffer_start_offset;
        for chunk in offsets_raw.chunks_exact(16) {
            let off = i64::from_le_bytes(chunk[0..8].try_into().unwrap());
            let ts = i64::from_le_bytes(chunk[8..16].try_into().unwrap());
            if off < 0 || (off as u64) >= file_len {
                return Err(EngineError::invalid("mcraw frame offset out of range"));
            }
            let off_u64 = off as u64;
            if off_u64 > max_frame_off {
                max_frame_off = off_u64;
            }
            frames.push(BufferOffset {
                offset: off_u64,
                timestamp_ns: ts,
            });
        }
        frames.sort_by_key(|f| f.timestamp_ns);
        reader.frames = frames;

        // 4. Scan tail extra items starting from max frame offset to find AUDIO_INDEX.
        reader.scan_extra_indices(max_frame_off)?;

        // Check whether audio chunks are int16 or float32 (peek first audio chunk header).
        if let Some(first_audio) = reader.audio_offsets.first() {
            if let Ok((atype, _)) = reader.read_item_header(first_audio.offset) {
                reader.audio_is_float = atype == TYPE_AUDIO_DATA_F32;
            }
        }

        // 5. Probe first decodable frame metadata (scan up to 8 frames like DngZip).
        let probe_limit = reader.frames.len().min(8);
        let mut found_meta: Option<McrawFrameMeta> = None;
        for idx in 0..probe_limit {
            if let Ok(fm) = reader.read_frame_metadata_only(idx) {
                if fm.width >= 2 && fm.height >= 2 {
                    found_meta = Some(fm);
                    break;
                }
            }
        }
        let first_meta = found_meta.ok_or_else(|| {
            EngineError::invalid("mcraw failed to read valid metadata from first frames")
        })?;

        let (fps_num, fps_den, duration_us) = compute_timing(&reader.frames);
        let has_audio = !reader.audio_offsets.is_empty()
            && reader.container.audio_sample_rate > 0
            && reader.container.audio_channels > 0;

        reader.probe = McrawProbeInfo {
            width: first_meta.width,
            height: first_meta.height,
            nb_frames: reader.frames.len() as u64,
            duration_us,
            fps_num,
            fps_den,
            has_audio,
            audio_sample_rate: if has_audio {
                reader.container.audio_sample_rate
            } else {
                0
            },
            audio_channels: if has_audio {
                reader.container.audio_channels
            } else {
                0
            },
            audio_is_float: reader.audio_is_float,
        };

        Ok(reader)
    }

    fn scan_extra_indices(&mut self, start_off: u64) -> Result<()> {
        let mut pos = start_off;
        while pos + 8 <= self.file_len {
            let (item_type, item_size) = self.read_item_header(pos)?;
            pos += 8;
            let payload_end = pos.saturating_add(item_size as u64);
            if payload_end > self.file_len {
                break;
            }
            match item_type {
                TYPE_BUFFER
                | TYPE_METADATA
                | TYPE_AUDIO_DATA
                | TYPE_AUDIO_DATA_METADATA
                | TYPE_AUDIO_DATA_F32
                | TYPE_GYRO_DATA
                | TYPE_GYRO_INDEX
                | TYPE_OIS_INDEX
                | TYPE_OIS_DATA
                | TYPE_ACCEL_INDEX
                | TYPE_ACCEL_DATA => {
                    pos = payload_end;
                }
                TYPE_AUDIO_INDEX => {
                    if (item_size as usize) < 16 {
                        pos = payload_end;
                        continue;
                    }
                    let mut hdr = [0u8; 16];
                    self.read_exact_at(pos, &mut hdr)?;
                    let num_audio = i64::from_le_bytes(hdr[0..8].try_into().unwrap());
                    let start_ts_ms = i64::from_le_bytes(hdr[8..16].try_into().unwrap());
                    if num_audio > 0 && num_audio <= 5_000_000 {
                        let Some(byte_len) = (num_audio as usize).checked_mul(16) else {
                            pos = payload_end;
                            continue;
                        };
                        let table_end = pos
                            .checked_add(16)
                            .and_then(|v| v.checked_add(byte_len as u64));
                        if table_end.is_some_and(|end| end <= self.file_len) {
                            let mut raw = try_alloc_zeroed_bytes(byte_len)?;
                            self.read_exact_at(pos + 16, &mut raw)?;
                            let mut aoffs = Vec::new();
                            aoffs.try_reserve_exact(num_audio as usize).map_err(|_| {
                                EngineError::nomem("Out of memory allocating mcraw audio index")
                            })?;
                            for c in raw.chunks_exact(16) {
                                let off = i64::from_le_bytes(c[0..8].try_into().unwrap());
                                let ts = i64::from_le_bytes(c[8..16].try_into().unwrap());
                                if off >= 0 && (off as u64) < self.file_len {
                                    aoffs.push(BufferOffset {
                                        offset: off as u64,
                                        timestamp_ns: ts,
                                    });
                                }
                            }
                            self.audio_offsets = aoffs;
                            self.audio_start_ts_ms = start_ts_ms;
                        }
                    }
                    // Note: in `Decoder.cpp`, AudioIndex's `item.size` does not always include the
                    // offset array size on some older MotionCam builds, so advance by actual read.
                    let actual_end = pos + 16 + (self.audio_offsets.len() as u64) * 16;
                    pos = actual_end.max(payload_end);
                }
                _ => break,
            }
        }
        Ok(())
    }

    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }

    /// Read ONLY the per-frame metadata JSON for `frame_idx` (skips the compressed RAW payload).
    pub fn read_frame_metadata_only(&self, frame_idx: usize) -> Result<McrawFrameMeta> {
        let entry = *self
            .frames
            .get(frame_idx)
            .ok_or_else(|| EngineError::invalid("mcraw frame index out of range"))?;
        let (btype, bsize) = self.read_item_header(entry.offset)?;
        if btype != TYPE_BUFFER {
            return Err(EngineError::invalid(format!(
                "mcraw frame {frame_idx}: expected BUFFER item, got {btype}"
            )));
        }
        let meta_off = entry
            .offset
            .checked_add(8)
            .and_then(|v| v.checked_add(bsize as u64))
            .ok_or_else(|| EngineError::invalid("mcraw frame metadata offset overflow"))?;
        let (mtype, msize) = self.read_item_header(meta_off)?;
        if mtype != TYPE_METADATA {
            return Err(EngineError::invalid(format!(
                "mcraw frame {frame_idx}: expected METADATA item, got {mtype}"
            )));
        }
        if msize as usize > MAX_JSON_BYTES {
            return Err(EngineError::invalid("mcraw frame metadata JSON too large"));
        }
        let json_off = meta_off
            .checked_add(8)
            .ok_or_else(|| EngineError::invalid("mcraw frame JSON offset overflow"))?;
        self.check_file_range(json_off, msize as u64)?;
        let mut json_buf = try_alloc_zeroed_bytes(msize as usize)?;
        self.read_exact_at(json_off, &mut json_buf)?;
        let json = parse_json(&json_buf)?;
        parse_frame_meta(&json, entry.timestamp_ns)
    }

    /// Return exact packed blob size (`4 + raw_len + json_len`) for `frame_idx` without copying.
    pub fn frame_blob_size(&self, frame_idx: usize) -> Result<usize> {
        let entry = *self
            .frames
            .get(frame_idx)
            .ok_or_else(|| EngineError::invalid("mcraw frame index out of range"))?;
        let (btype, bsize) = self.read_item_header(entry.offset)?;
        if btype != TYPE_BUFFER {
            return Err(EngineError::invalid(format!(
                "mcraw frame {frame_idx}: expected BUFFER item, got {btype}"
            )));
        }
        if (bsize as usize) > MAX_FRAME_BYTES {
            return Err(EngineError::invalid("mcraw frame payload exceeds limit"));
        }
        let meta_off = entry
            .offset
            .checked_add(8)
            .and_then(|v| v.checked_add(bsize as u64))
            .ok_or_else(|| EngineError::invalid("mcraw frame metadata offset overflow"))?;
        let (mtype, msize) = self.read_item_header(meta_off)?;
        if mtype != TYPE_METADATA {
            return Err(EngineError::invalid(format!(
                "mcraw frame {frame_idx}: expected METADATA item, got {mtype}"
            )));
        }
        if (msize as usize) > MAX_JSON_BYTES {
            return Err(EngineError::invalid("mcraw frame JSON exceeds limit"));
        }
        let json_off = meta_off
            .checked_add(8)
            .ok_or_else(|| EngineError::invalid("mcraw frame JSON offset overflow"))?;
        self.check_file_range(json_off, msize as u64)?;
        4usize
            .checked_add(bsize as usize)
            .and_then(|v| v.checked_add(msize as usize))
            .ok_or_else(|| EngineError::invalid("mcraw frame blob size overflow"))
    }

    /// Thread-safe: read compressed RAW payload + frame metadata JSON into caller-provided `dst`
    /// as a self-describing packed blob `[u32_le raw_len][raw_bytes][json_bytes]`.
    pub fn read_frame_blob_into(&self, frame_idx: usize, dst: &mut [u8]) -> Result<usize> {
        let entry = *self
            .frames
            .get(frame_idx)
            .ok_or_else(|| EngineError::invalid("mcraw frame index out of range"))?;
        let (btype, bsize) = self.read_item_header(entry.offset)?;
        if btype != TYPE_BUFFER {
            return Err(EngineError::invalid(format!(
                "mcraw frame {frame_idx}: expected BUFFER item, got {btype}"
            )));
        }
        if (bsize as usize) > MAX_FRAME_BYTES {
            return Err(EngineError::invalid("mcraw frame payload exceeds limit"));
        }
        let raw_data_off = entry
            .offset
            .checked_add(8)
            .ok_or_else(|| EngineError::invalid("mcraw frame payload offset overflow"))?;
        let meta_off = raw_data_off
            .checked_add(bsize as u64)
            .ok_or_else(|| EngineError::invalid("mcraw frame metadata offset overflow"))?;
        let (mtype, msize) = self.read_item_header(meta_off)?;
        if mtype != TYPE_METADATA {
            return Err(EngineError::invalid(format!(
                "mcraw frame {frame_idx}: expected METADATA item, got {mtype}"
            )));
        }
        if (msize as usize) > MAX_JSON_BYTES {
            return Err(EngineError::invalid("mcraw frame JSON exceeds limit"));
        }
        let raw_end = 4usize
            .checked_add(bsize as usize)
            .ok_or_else(|| EngineError::invalid("mcraw frame blob size overflow"))?;
        let total = raw_end
            .checked_add(msize as usize)
            .ok_or_else(|| EngineError::invalid("mcraw frame blob size overflow"))?;
        if dst.len() < total {
            return Err(EngineError::nomem(
                "mcraw blob destination buffer too small",
            ));
        }
        let meta_data_off = meta_off
            .checked_add(8)
            .ok_or_else(|| EngineError::invalid("mcraw frame JSON offset overflow"))?;
        dst[0..4].copy_from_slice(&bsize.to_le_bytes());
        self.read_exact_at(raw_data_off, &mut dst[4..raw_end])?;
        self.read_exact_at(meta_data_off, &mut dst[raw_end..total])?;
        Ok(total)
    }

    /// Convenience helper returning an owned frame blob `Vec<u8>`.
    pub fn read_frame_blob(&self, frame_idx: usize) -> Result<Vec<u8>> {
        let sz = self.frame_blob_size(frame_idx)?;
        let mut buf = try_alloc_zeroed_bytes(sz)?;
        let written = self.read_frame_blob_into(frame_idx, &mut buf)?;
        buf.truncate(written);
        Ok(buf)
    }

    /// Parse a packed frame blob into `(raw_payload, DngMetadata, McrawFrameMeta)`.
    pub fn parse_frame_blob<'a>(
        &self,
        blob: &'a [u8],
    ) -> Result<(&'a [u8], DngMetadata, McrawFrameMeta)> {
        if blob.len() < 6 {
            return Err(EngineError::invalid("mcraw frame blob truncated"));
        }
        let raw_len = u32::from_le_bytes([blob[0], blob[1], blob[2], blob[3]]) as usize;
        if raw_len > MAX_FRAME_BYTES {
            return Err(EngineError::invalid(
                "mcraw frame blob payload exceeds limit",
            ));
        }
        let raw_end = 4usize
            .checked_add(raw_len)
            .ok_or_else(|| EngineError::invalid("mcraw frame blob length overflow"))?;
        if raw_end > blob.len() {
            return Err(EngineError::invalid("mcraw frame blob length mismatch"));
        }
        let raw_bytes = &blob[4..raw_end];
        let json_bytes = &blob[raw_end..];
        if json_bytes.len() > MAX_JSON_BYTES {
            return Err(EngineError::invalid("mcraw frame blob JSON exceeds limit"));
        }
        let json = parse_json(json_bytes)?;
        let fmeta = parse_frame_meta(&json, 0)?;
        let dng_meta = build_dng_metadata(&self.container, &fmeta)?;
        Ok((raw_bytes, dng_meta, fmeta))
    }

    /// Decode a packed frame blob into Bayer `u16` pixels (`bayer_buf`) and its `DngMetadata`.
    pub fn decode_frame_blob(&self, blob: &[u8], bayer_buf: &mut Vec<u16>) -> Result<DngMetadata> {
        let (raw_bytes, dng_meta, fmeta) = self.parse_frame_blob(blob)?;
        let w = fmeta.width as usize;
        let h = fmeta.height as usize;
        let pixels = w
            .checked_mul(h)
            .ok_or_else(|| EngineError::invalid("mcraw frame pixel count overflow"))?;
        // Validate compressed/uncompressed payload header & minimum size BEFORE resizing bayer_buf.
        validate_mcraw_payload(
            raw_bytes,
            w,
            h,
            fmeta.row_stride as usize,
            fmeta.is_compressed,
            fmeta.compression_type,
            &fmeta.pixel_format,
        )?;
        try_resize_u16(bayer_buf, pixels)?;
        if !fmeta.is_compressed {
            decode_mcraw_uncompressed(
                raw_bytes,
                w,
                h,
                fmeta.row_stride as usize,
                &fmeta.pixel_format,
                bayer_buf,
            )?;
        } else {
            match fmeta.compression_type {
                MOTIONCAM_COMPRESSION_CURRENT => {
                    decode_mcraw_type7(raw_bytes, w, h, bayer_buf)?;
                }
                MOTIONCAM_COMPRESSION_LEGACY => {
                    decode_mcraw_type6_legacy(raw_bytes, w, h, bayer_buf)?;
                }
                other => {
                    return Err(EngineError::unsupported(format!(
                        "mcraw unsupported compressionType {other}"
                    )));
                }
            }
        }
        Ok(dng_meta)
    }

    /// Concatenate all embedded audio chunks into an in-memory RIFF/WAV file aligned to frame 0.
    pub fn build_audio_wav(&self) -> Result<Vec<u8>> {
        if self.audio_offsets.is_empty()
            || self.container.audio_sample_rate == 0
            || self.container.audio_channels == 0
        {
            return Err(EngineError::invalid("mcraw container has no audio"));
        }
        let sr = self.container.audio_sample_rate;
        let ch = self.container.audio_channels;
        if sr == 0 || ch == 0 {
            return Err(EngineError::invalid("mcraw invalid audio format"));
        }
        let mut is_float = self.audio_is_float;
        let mut first_audio_ts_ns: Option<i64> = None;
        let mut pcm_bytes: Vec<u8> = Vec::new();

        for (i, aoff) in self.audio_offsets.iter().enumerate() {
            let (atype, asize) = self.read_item_header(aoff.offset)?;
            if atype != TYPE_AUDIO_DATA && atype != TYPE_AUDIO_DATA_F32 {
                return Err(EngineError::invalid(format!(
                    "mcraw audio chunk {i} unexpected item type {atype}"
                )));
            }
            if i == 0 {
                is_float = atype == TYPE_AUDIO_DATA_F32;
            } else if (atype == TYPE_AUDIO_DATA_F32) != is_float {
                return Err(EngineError::invalid(
                    "mcraw mixed int16 and float32 audio chunks",
                ));
            }
            let audio_data_off = aoff
                .offset
                .checked_add(8)
                .ok_or_else(|| EngineError::invalid("mcraw audio offset overflow"))?;
            // Validate file range BEFORE growing pcm_bytes so truncated files cannot OOM.
            self.check_file_range(audio_data_off, asize as u64)?;
            let new_len = pcm_bytes
                .len()
                .checked_add(asize as usize)
                .ok_or_else(|| EngineError::nomem("mcraw audio length overflow"))?;
            if new_len > MAX_AUDIO_WAV_BYTES.saturating_sub(44) {
                return Err(EngineError::nomem(
                    "mcraw audio track exceeds 512 MiB limit",
                ));
            }
            let start = pcm_bytes.len();
            pcm_bytes
                .try_reserve(asize as usize)
                .map_err(|_| EngineError::nomem("Out of memory growing mcraw audio buffer"))?;
            pcm_bytes.resize(new_len, 0);
            self.read_exact_at(audio_data_off, &mut pcm_bytes[start..new_len])?;

            // Optional trailing AUDIO_DATA_METADATA item carrying exact nanosecond start timestamp.
            if i == 0 {
                if let Some(meta_off) = audio_data_off.checked_add(asize as u64) {
                    if meta_off
                        .checked_add(16)
                        .is_some_and(|end| end <= self.file_len)
                    {
                        if let Ok((mtype, msize)) = self.read_item_header(meta_off) {
                            if mtype == TYPE_AUDIO_DATA_METADATA && msize >= 8 {
                                let mut ts_buf = [0u8; 8];
                                if self.read_exact_at(meta_off + 8, &mut ts_buf).is_ok() {
                                    let ts = i64::from_le_bytes(ts_buf);
                                    if ts > 0 {
                                        first_audio_ts_ns = Some(ts);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let bytes_per_sample: usize = if is_float { 4 } else { 2 };
        let frame_align = (ch as usize)
            .checked_mul(bytes_per_sample)
            .ok_or_else(|| EngineError::invalid("mcraw audio frame_align overflow"))?;
        if frame_align == 0 || frame_align > u16::MAX as usize {
            return Err(EngineError::invalid(
                "mcraw invalid audio channels / block_align",
            ));
        }
        // Truncate any trailing partial sample frame.
        let aligned_len = (pcm_bytes.len() / frame_align) * frame_align;
        pcm_bytes.truncate(aligned_len);

        // Align audio start to video frame 0 when both timestamps are on the same nanosecond clock.
        let mut lead_silence_bytes = 0usize;
        let mut trim_bytes = 0usize;
        if let (Some(ats), Some(v0)) = (first_audio_ts_ns, self.frames.first()) {
            let vts = v0.timestamp_ns;
            if vts > 0 {
                let delta_ns: i128 = (ats as i128) - (vts as i128);
                // Only apply when timestamps are within +-5s (same monotonic clock domain).
                if delta_ns.abs() < 5_000_000_000i128 {
                    let delta_frames =
                        ((delta_ns.unsigned_abs() * sr as u128) / 1_000_000_000u128) as usize;
                    let delta_bytes = delta_frames.saturating_mul(frame_align);
                    if delta_ns < 0 {
                        trim_bytes = delta_bytes.min(pcm_bytes.len());
                    } else if delta_bytes <= MAX_AUDIO_WAV_BYTES / 4 {
                        lead_silence_bytes = delta_bytes;
                    }
                }
            }
        }

        let payload = &pcm_bytes[trim_bytes..];
        let data_len = lead_silence_bytes
            .checked_add(payload.len())
            .ok_or_else(|| EngineError::nomem("mcraw WAV size overflow"))?;
        let total_wav_len = 44usize
            .checked_add(data_len)
            .ok_or_else(|| EngineError::nomem("mcraw WAV total size overflow"))?;
        if total_wav_len > MAX_AUDIO_WAV_BYTES {
            return Err(EngineError::nomem(
                "mcraw synthesized WAV exceeds 512 MiB limit",
            ));
        }
        if data_len > (u32::MAX as usize - 44) {
            return Err(EngineError::nomem("mcraw WAV exceeds 4 GiB RIFF limit"));
        }

        let format_tag: u16 = if is_float { 3 } else { 1 }; // 1=PCM, 3=IEEE_FLOAT
        let bits_per_sample: u16 = (bytes_per_sample * 8) as u16;
        let byte_rate: u32 = sr.saturating_mul(frame_align as u32);
        let block_align: u16 = frame_align as u16;
        let riff_size: u32 = (36 + data_len) as u32;

        let mut wav = Vec::new();
        wav.try_reserve_exact(total_wav_len)
            .map_err(|_| EngineError::nomem("Out of memory allocating mcraw WAV buffer"))?;
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&riff_size.to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&format_tag.to_le_bytes());
        wav.extend_from_slice(&ch.to_le_bytes());
        wav.extend_from_slice(&sr.to_le_bytes());
        wav.extend_from_slice(&byte_rate.to_le_bytes());
        wav.extend_from_slice(&block_align.to_le_bytes());
        wav.extend_from_slice(&bits_per_sample.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data_len as u32).to_le_bytes());
        if lead_silence_bytes > 0 {
            wav.resize(44 + lead_silence_bytes, 0);
        }
        wav.extend_from_slice(payload);
        Ok(wav)
    }
}

fn parse_illuminant(val: Option<&JsonValue>, default_code: u16) -> u16 {
    let Some(v) = val else {
        return default_code;
    };
    if let Some(n) = v.as_u32() {
        return n as u16;
    }
    if let Some(s) = v.as_str() {
        return match s.to_ascii_lowercase().as_str() {
            "standarda" | "a" => 17,
            "standardb" | "b" => 18,
            "standardc" | "c" => 19,
            "d55" => 20,
            "d65" => 21,
            "d75" => 22,
            "d50" => 23,
            "iso_studio_tungsten" => 24,
            _ => default_code,
        };
    }
    default_code
}

fn parse_cfa(s: &str) -> Result<CfaPattern> {
    match s.to_ascii_lowercase().as_str() {
        "rggb" => Ok(CfaPattern::RGGB),
        "bggr" => Ok(CfaPattern::BGGR),
        "grbg" => Ok(CfaPattern::GRBG),
        "gbrg" => Ok(CfaPattern::GBRG),
        other => Err(EngineError::unsupported(format!(
            "mcraw unsupported sensorArrangement '{other}'"
        ))),
    }
}

fn parse_black_level(val: Option<&JsonValue>) -> Option<[f32; 4]> {
    let arr = val?.as_f32_vec()?;
    if arr.len() >= 4 {
        Some([arr[0], arr[1], arr[2], arr[3]])
    } else if arr.len() == 1 {
        Some([arr[0]; 4])
    } else {
        None
    }
}

fn parse_container_meta(json: &JsonValue) -> Result<McrawContainerMeta> {
    // Official MotionCam JSON spells this "sensorArrangment" (missing 'e'); accept both.
    let arr_str = json
        .get("sensorArrangment")
        .or_else(|| json.get("sensorArrangement"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| EngineError::invalid("mcraw container JSON missing sensorArrangment"))?;
    let cfa = parse_cfa(arr_str)?;

    let black_level = parse_black_level(json.get("blackLevel")).unwrap_or([0.0; 4]);
    let white_level = json
        .get("whiteLevel")
        .and_then(|v| v.as_f64())
        .unwrap_or(1023.0) as f32;

    let extra = json.get("extraData");
    let audio_sample_rate = extra
        .and_then(|e| e.get("audioSampleRate"))
        .and_then(|v| v.as_u32())
        .unwrap_or(0);
    let audio_channels = extra
        .and_then(|e| e.get("audioChannels"))
        .and_then(|v| v.as_u32())
        .and_then(|v| u16::try_from(v).ok())
        .filter(|&c| (c as usize).saturating_mul(4) <= u16::MAX as usize)
        .unwrap_or(0);

    let disable_shading_map = json
        .get("deviceSpecificProfile")
        .and_then(|p| p.get("disableShadingMap"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    Ok(McrawContainerMeta {
        cfa,
        black_level,
        white_level: white_level.max(1.0),
        color_matrix_1: json.get("colorMatrix1").and_then(|v| v.as_f64_array()),
        color_matrix_2: json.get("colorMatrix2").and_then(|v| v.as_f64_array()),
        calibration_matrix_1: json
            .get("calibrationMatrix1")
            .and_then(|v| v.as_f64_array()),
        calibration_matrix_2: json
            .get("calibrationMatrix2")
            .and_then(|v| v.as_f64_array()),
        forward_matrix_1: json.get("forwardMatrix1").and_then(|v| v.as_f64_array()),
        forward_matrix_2: json.get("forwardMatrix2").and_then(|v| v.as_f64_array()),
        illuminant_1: parse_illuminant(json.get("colorIlluminant1"), 21),
        illuminant_2: parse_illuminant(json.get("colorIlluminant2"), 17),
        audio_sample_rate,
        audio_channels,
        disable_shading_map,
    })
}

fn parse_frame_meta(json: &JsonValue, fallback_ts_ns: i64) -> Result<McrawFrameMeta> {
    let width = json
        .get("width")
        .and_then(|v| v.as_u32())
        .ok_or_else(|| EngineError::invalid("mcraw frame JSON missing width"))?;
    let height = json
        .get("height")
        .and_then(|v| v.as_u32())
        .ok_or_else(|| EngineError::invalid("mcraw frame JSON missing height"))?;
    if width < 2 || height < 2 || width > 16384 || height > 16384 {
        return Err(EngineError::invalid(format!(
            "mcraw frame dimensions out of range: {width}x{height}"
        )));
    }
    let original_width = json
        .get("originalWidth")
        .and_then(|v| v.as_u32())
        .filter(|&v| v >= width && v <= 16384)
        .unwrap_or(width);
    let original_height = json
        .get("originalHeight")
        .and_then(|v| v.as_u32())
        .filter(|&v| v >= height && v <= 16384)
        .unwrap_or(height);
    let row_stride = json
        .get("rowStride")
        .and_then(|v| v.as_u32())
        .unwrap_or(width * 2);
    let is_compressed = json
        .get("isCompressed")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let compression_type = json
        .get("compressionType")
        .and_then(|v| v.as_u32())
        .unwrap_or(MOTIONCAM_COMPRESSION_CURRENT);
    let pixel_format = json
        .get("pixelFormat")
        .and_then(|v| v.as_str())
        .unwrap_or("raw16")
        .to_owned();
    let as_shot_neutral = json.get("asShotNeutral").and_then(|v| v.as_f64_array());
    let dynamic_black_level = parse_black_level(json.get("dynamicBlackLevel"));
    let dynamic_white_level = json
        .get("dynamicWhiteLevel")
        .and_then(|v| v.as_f64())
        .filter(|&w| w > 0.0)
        .map(|w| w as f32);
    let lens_shading_raw = parse_lens_shading_raw(json);
    let timestamp_ns = json
        .get("timestamp")
        .and_then(|v| v.as_i64())
        .unwrap_or(fallback_ts_ns);

    Ok(McrawFrameMeta {
        width,
        height,
        original_width,
        original_height,
        row_stride,
        is_compressed,
        compression_type,
        pixel_format,
        as_shot_neutral,
        dynamic_black_level,
        dynamic_white_level,
        lens_shading_raw,
        timestamp_ns,
    })
}

fn parse_lens_shading_raw(json: &JsonValue) -> Option<(usize, usize, [Vec<f32>; 4])> {
    let mw = json.get("lensShadingMapWidth")?.as_u32()? as usize;
    let mh = json.get("lensShadingMapHeight")?.as_u32()? as usize;
    if !(2..=64).contains(&mw) || !(2..=64).contains(&mh) {
        return None;
    }
    let outer = json.get("lensShadingMap")?.as_array()?;
    if outer.len() != 4 {
        return None;
    }
    let c0 = outer[0].as_f32_vec()?;
    let c1 = outer[1].as_f32_vec()?;
    let c2 = outer[2].as_f32_vec()?;
    let c3 = outer[3].as_f32_vec()?;
    Some((mw, mh, [c0, c1, c2, c3]))
}

fn build_dng_metadata(
    container: &McrawContainerMeta,
    frame: &McrawFrameMeta,
) -> Result<DngMetadata> {
    let black_level = frame.dynamic_black_level.unwrap_or(container.black_level);
    let white_level = frame
        .dynamic_white_level
        .unwrap_or(container.white_level)
        .max(1.0);
    let lens_shading = if container.disable_shading_map {
        None
    } else {
        frame.lens_shading_raw.as_ref().and_then(|(mw, mh, chs)| {
            LensShadingMap::from_camera2_rgbg(
                container.cfa,
                *mw,
                *mh,
                chs.clone(),
                frame.width,
                frame.height,
                frame.original_width,
                frame.original_height,
            )
        })
    };
    Ok(DngMetadata {
        little_endian: true,
        photometric: crate::tiff_dng::RawPhotometric::BayerCfa,
        samples_per_pixel: 1,
        raw_w: frame.width,
        raw_h: frame.height,
        crop_x: 0,
        crop_y: 0,
        crop_w: frame.width,
        crop_h: frame.height,
        bits_per_sample: 16,
        compression: DngCompression::Uncompressed,
        layout: DataLayout::Strips {
            rows_per_strip: frame.height,
            offsets: Vec::new(),
            byte_counts: Vec::new(),
        },
        raw_cfa: container.cfa,
        crop_cfa: container.cfa,
        black_level,
        white_level,
        linearization_table: None,
        color_matrix_1: container.color_matrix_1,
        color_matrix_2: container.color_matrix_2,
        camera_calibration_1: container.calibration_matrix_1,
        camera_calibration_2: container.calibration_matrix_2,
        forward_matrix_1: container.forward_matrix_1,
        forward_matrix_2: container.forward_matrix_2,
        illuminant_1: container.illuminant_1,
        illuminant_2: container.illuminant_2,
        as_shot_neutral: frame.as_shot_neutral,
        as_shot_white_xy: None,
        lens_shading,
    })
}

/// Derive nominal `(fps_num, fps_den, duration_us)` from sorted frame nanosecond timestamps.
///
/// Uses average rate across the full span so CFR video duration matches embedded audio duration
/// (preventing A/V drift on Camera2 sensors running at e.g. 30.30 fps), while snapping within
/// ±0.15% to clean cinema/broadcast rationals (`24/1`, `25/1`, `30000/1001`, `30/1`, `60/1`, etc.).
fn compute_timing(frames: &[BufferOffset]) -> (u32, u32, i64) {
    if frames.len() < 2 {
        return (25, 1, 0);
    }
    let first = frames.first().unwrap().timestamp_ns;
    let last = frames.last().unwrap().timestamp_ns;
    let span_ns: i128 = (last as i128) - (first as i128);
    if span_ns <= 0 {
        return (25, 1, 0);
    }
    let n_intervals = (frames.len() - 1) as f64;
    let avg_fps = (n_intervals * 1e9) / (span_ns as f64);
    if !avg_fps.is_finite() || avg_fps < 1.0 || avg_fps > 240.0 {
        return (25, 1, 0);
    }

    const STANDARDS: &[(u32, u32)] = &[
        (24000, 1001),
        (24, 1),
        (25, 1),
        (30000, 1001),
        (30, 1),
        (48, 1),
        (50, 1),
        (60000, 1001),
        (60, 1),
        (120, 1),
    ];
    let mut best = ((avg_fps * 1000.0).round() as u32, 1000u32);
    let mut best_rel_err = 0.0015f64;
    for &(num, den) in STANDARDS {
        let std_fps = (num as f64) / (den as f64);
        let rel_err = (avg_fps - std_fps).abs() / std_fps;
        if rel_err <= best_rel_err {
            best_rel_err = rel_err;
            best = (num, den);
        }
    }
    // Include last frame's nominal display duration so N frames at 30fps reports N/30s.
    let one_frame_ns = (span_ns as f64) / n_intervals;
    let total_us = ((span_ns as f64 + one_frame_ns) / 1000.0).round() as i64;
    (best.0, best.1, total_us.max(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timing_snaps_standard_and_preserves_off_nominal_for_av_sync() {
        // Exact 24.000 fps
        let f24: Vec<BufferOffset> = (0..120)
            .map(|i| BufferOffset {
                offset: 0,
                timestamp_ns: 1_000_000_000 + (i as i64) * 41_666_667,
            })
            .collect();
        let (n, d, dur) = compute_timing(&f24);
        assert_eq!((n, d), (24, 1));
        assert!((dur - 5_000_000).abs() < 5_000);

        // Off-nominal 30.305 fps (real MotionCam Camera2 sample): preserves exact rate for A/V sync
        let f303: Vec<BufferOffset> = (0..116)
            .map(|i| BufferOffset {
                offset: 0,
                timestamp_ns: 5_070_880_731_945 + (i as i64) * 32_998_000,
            })
            .collect();
        let (n2, d2, _) = compute_timing(&f303);
        assert_eq!((n2, d2), (30305, 1000));
    }

    #[test]
    fn parse_frame_blob_rejects_u32_max_length_without_overflow_panic() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("prf_mcraw_ovf_{}.tmp", std::process::id()));
        std::fs::write(&path, b"01234567").unwrap();
        let file = File::open(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let reader = McrawReader {
            source: FdSource::Owned(file),
            file_len: 8,
            container: McrawContainerMeta {
                cfa: CfaPattern::RGGB,
                black_level: [0.0; 4],
                white_level: 1023.0,
                color_matrix_1: None,
                color_matrix_2: None,
                calibration_matrix_1: None,
                calibration_matrix_2: None,
                forward_matrix_1: None,
                forward_matrix_2: None,
                illuminant_1: 21,
                illuminant_2: 17,
                audio_sample_rate: 0,
                audio_channels: 0,
                disable_shading_map: false,
            },
            frames: Vec::new(),
            audio_offsets: Vec::new(),
            audio_start_ts_ms: 0,
            audio_is_float: false,
            probe: McrawProbeInfo {
                width: 0,
                height: 0,
                nb_frames: 0,
                duration_us: 0,
                fps_num: 0,
                fps_den: 0,
                has_audio: false,
                audio_sample_rate: 0,
                audio_channels: 0,
                audio_is_float: false,
            },
        };
        // On 32-bit targets `4 + u32::MAX as usize` wraps to 3 <= blob.len(); must return Err.
        for bad_len in [u32::MAX, u32::MAX - 3, (MAX_FRAME_BYTES as u32) + 1] {
            let mut blob = Vec::new();
            blob.extend_from_slice(&bad_len.to_le_bytes());
            blob.extend_from_slice(b"{}");
            let err = reader
                .parse_frame_blob(&blob)
                .expect_err("malicious raw_len must fail cleanly");
            assert_eq!(err.ffi_code(), 2);
        }

        // Tiny blob claiming 16384x16384 compressed frame must fail BEFORE resizing bayer_buf!
        let mut huge_blob = Vec::new();
        huge_blob.extend_from_slice(&20u32.to_le_bytes());
        huge_blob.extend_from_slice(&[0u8; 20]);
        huge_blob.extend_from_slice(
            br#"{"width":16384,"height":16384,"isCompressed":true,"compressionType":7}"#,
        );
        let mut bayer_buf = Vec::new();
        assert!(reader
            .decode_frame_blob(&huge_blob, &mut bayer_buf)
            .is_err());
        assert_eq!(
            bayer_buf.capacity(),
            0,
            "bayer_buf must not be allocated on invalid huge payload"
        );

        // Extreme timestamps in compute_timing must not overflow i64.
        let extreme = vec![
            BufferOffset {
                offset: 0,
                timestamp_ns: i64::MIN,
            },
            BufferOffset {
                offset: 0,
                timestamp_ns: i64::MAX,
            },
        ];
        let (fps_n, fps_d, dur) = compute_timing(&extreme);
        assert!(fps_n > 0 && fps_d > 0 && dur >= 0);

        // Malicious container with nframes = 10_000_000 on tiny file must reject before 160 MiB alloc.
        let bad_path = dir.join(format!("prf_mcraw_bigidx_{}.mcraw", std::process::id()));
        let mut bad_mc = Vec::new();
        bad_mc.extend_from_slice(b"MOTION ");
        bad_mc.push(3);
        let cjson = br#"{"sensorArrangment":"rggb","extraData":{"audioSampleRate":48000,"audioChannels":70000}}"#;
        bad_mc.extend_from_slice(&TYPE_METADATA.to_le_bytes());
        bad_mc.extend_from_slice(&(cjson.len() as u32).to_le_bytes());
        bad_mc.extend_from_slice(cjson);
        bad_mc.extend_from_slice(&TYPE_BUFFER_INDEX.to_le_bytes());
        bad_mc.extend_from_slice(&16u32.to_le_bytes());
        bad_mc.extend_from_slice(&INDEX_MAGIC.to_le_bytes());
        bad_mc.extend_from_slice(&10_000_000i32.to_le_bytes());
        bad_mc.extend_from_slice(&0i64.to_le_bytes());
        std::fs::write(&bad_path, &bad_mc).unwrap();
        assert!(McrawReader::open_path(&bad_path).is_err());
        let _ = std::fs::remove_file(&bad_path);
    }
}
