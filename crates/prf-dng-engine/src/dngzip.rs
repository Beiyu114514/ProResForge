//! Pure-Rust zero-copy ZIP64 reader for MotionCam CinemaDNG sequences (`dngzip`).
//!
//! Replaces `app/src/main/cpp/dngzip.cpp` + C `zlib` with a self-contained, thread-safe
//! implementation using `FileExt::read_at` (`pread64` on 32-bit & 64-bit Android/Linux):
//! * Never closes caller-owned SAF file descriptors (`ManuallyDrop<File>`).
//! * Supports ZIP64 archives > 4 GiB (EOCD + ZIP64 EOCD Locator + ZIP64 EOCD + ZIP64 extra `0x0001`).
//! * Frame selection: prioritizes `^frame[_-]?\d+\.dng$` (case-insensitive basename),
//!   falling back to all non-hidden `*.dng` entries when none match; natural-order sorted.
//! * Extracts embedded `audio.wav` (case-insensitive basename).
//! * Supports `STORE` (method 0) and pure-Rust RFC 1951 raw `DEFLATE` (method 8, 9-bit LUT +
//!   streaming 256 KiB chunked reader) with fast slice-by-4 IEEE 802.3 CRC-32 verification.

use crate::error::{EngineError, Result};
use std::cmp::Ordering;
use std::fs::File;
use std::io::{Seek, SeekFrom};
use std::mem::ManuallyDrop;
use std::os::unix::fs::FileExt;
use std::os::unix::io::{FromRawFd, RawFd};
use std::path::Path;
use std::sync::OnceLock;

const SIG_EOCD: u32 = 0x0605_4b50;
const SIG_ZIP64_LOC: u32 = 0x0706_4b50;
const SIG_ZIP64_EOCD: u32 = 0x0606_4b50;
const SIG_CD_HEADER: u32 = 0x0201_4b50;
const SIG_LOCAL_HEADER: u32 = 0x0403_4b50;

const METHOD_STORE: u16 = 0;
const METHOD_DEFLATE: u16 = 8;

/// Maximum uncompressed entry size allowed into RAM (512 MiB, DoS guard matching old `dngzip.cpp`).
pub const MAX_ENTRY_USIZE: u64 = 512 * 1024 * 1024;
/// Maximum central directory size allowed into RAM (128 MiB).
const MAX_CD_SIZE: u64 = 128 * 1024 * 1024;
const STREAM_BUF_BYTES: usize = 256 * 1024;

/// Return `true` if `head` starts with local ZIP header magic `PK\x03\x04`.
#[inline]
pub fn is_zip_magic(head: &[u8]) -> bool {
    head.len() >= 4 && head[0] == 0x50 && head[1] == 0x4b && head[2] == 0x03 && head[3] == 0x04
}

/// One indexed entry from the ZIP Central Directory.
#[derive(Debug, Clone)]
pub struct DngZipEntry {
    pub name: String,
    pub method: u16,
    pub csize: u64,
    pub usize: u64,
    pub lho: u64,
    pub crc: u32,
}

/// Thread-safe random-access reader for DNG sequence ZIP / ZIP64 containers.
///
/// Uses `FileExt::read_at` (`pread64`) for all reads so worker threads may read
/// different frames concurrently without locking or mutating the kernel fd offset.
pub struct DngZipReader {
    file: ManuallyDrop<File>,
    owns_fd: bool,
    file_len: u64,
    frames: Vec<DngZipEntry>,
    audio: Option<DngZipEntry>,
    /// Diagnostic summary string of first few ZIP entry names when 0 frames matched.
    pub diag_sample_names: Vec<String>,
    pub used_fallback_dng_match: bool,
}

impl Drop for DngZipReader {
    fn drop(&mut self) {
        if self.owns_fd {
            // SAFETY: `self.owns_fd` is only set by `open_path`, where `self.file` owns its fd.
            unsafe {
                ManuallyDrop::drop(&mut self.file);
            }
        }
    }
}

#[inline]
fn rd16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

#[inline]
fn rd32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[inline]
fn rd64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
        b[off + 4],
        b[off + 5],
        b[off + 6],
        b[off + 7],
    ])
}

fn read_exact_at(file: &File, mut off: u64, mut dst: &mut [u8]) -> Result<()> {
    while !dst.is_empty() {
        let n = match file.read_at(dst, off) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(EngineError::invalid(format!(
                    "zip pread64 failed at {off}: {e}"
                )))
            }
        };
        if n == 0 {
            return Err(EngineError::invalid(format!(
                "zip unexpected EOF at offset {off} ({} bytes remaining)",
                dst.len()
            )));
        }
        off = off
            .checked_add(n as u64)
            .ok_or_else(|| EngineError::invalid("zip offset overflow"))?;
        dst = &mut dst[n..];
    }
    Ok(())
}

fn basename_of(path: &str) -> &str {
    match path.rfind(['/', '\\']) {
        Some(pos) => &path[pos + 1..],
        None => path,
    }
}

fn has_ext_ignore_ascii_case(base: &str, ext: &str) -> bool {
    base.len() > ext.len()
        && base.is_char_boundary(base.len() - ext.len())
        && base[base.len() - ext.len()..].eq_ignore_ascii_case(ext)
}

/// Primary MotionCam/DNG sequence naming rule: `^frame[_-]?\d+\.dng$` (case-insensitive basename).
fn is_primary_dng_frame_name(raw_name: &str) -> bool {
    let base = basename_of(raw_name);
    if !has_ext_ignore_ascii_case(base, ".dng") {
        return false;
    }
    let stem = &base[..base.len() - 4];
    let sb = stem.as_bytes();
    if sb.len() < 6 || !sb[..5].eq_ignore_ascii_case(b"frame") {
        return false;
    }
    let mut i = 5usize;
    if i < sb.len() && (sb[i] == b'-' || sb[i] == b'_') {
        i += 1;
    }
    if i >= sb.len() {
        return false;
    }
    sb[i..].iter().all(|b| b.is_ascii_digit())
}

fn is_audio_wav_name(raw_name: &str) -> bool {
    basename_of(raw_name).eq_ignore_ascii_case("audio.wav")
}

/// Strict weak ordering natural comparison (`frame-2.dng < frame-10.dng`).
/// Numeric runs compare by integer value (leading zeros stripped), breaking numeric ties
/// by shorter digit run first, then falling back to byte comparison.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let (mut i, mut j) = (0usize, 0usize);
    while i < ab.len() && j < bb.len() {
        let da = ab[i].is_ascii_digit();
        let db = bb[j].is_ascii_digit();
        if da && db {
            let mut ei = i;
            let mut ej = j;
            while ei < ab.len() && ab[ei].is_ascii_digit() {
                ei += 1;
            }
            while ej < bb.len() && bb[ej].is_ascii_digit() {
                ej += 1;
            }
            let mut si = i;
            let mut sj = j;
            while si + 1 < ei && ab[si] == b'0' {
                si += 1;
            }
            while sj + 1 < ej && bb[sj] == b'0' {
                sj += 1;
            }
            let la = ei - si;
            let lb = ej - sj;
            if la != lb {
                return la.cmp(&lb);
            }
            let num_cmp = ab[si..ei].cmp(&bb[sj..ej]);
            if num_cmp != Ordering::Equal {
                return num_cmp;
            }
            let run_cmp = (ei - i).cmp(&(ej - j));
            if run_cmp != Ordering::Equal {
                return run_cmp;
            }
            i = ei;
            j = ej;
        } else {
            if ab[i] != bb[j] {
                return ab[i].cmp(&bb[j]);
            }
            i += 1;
            j += 1;
        }
    }
    (ab.len() - i).cmp(&(bb.len() - j))
}

impl DngZipReader {
    /// Open a ZIP / ZIP64 archive on a borrowed POSIX `fd` (caller retains ownership and closes it).
    ///
    /// If `file_len <= 0` (e.g. Android SAF `statSize == -1`), falls back to `fstat` / `lseek64`.
    ///
    /// # Safety
    /// `fd` must remain open and valid for the lifetime of the returned `DngZipReader`.
    pub unsafe fn open_borrowed_fd(fd: RawFd, file_len: i64) -> Result<Self> {
        if fd < 0 {
            return Err(EngineError::invalid("zip: invalid fd"));
        }
        let file = ManuallyDrop::new(File::from_raw_fd(fd));
        Self::open_inner(file, false, file_len)
    }

    /// Open a ZIP / ZIP64 archive by filesystem path (owns its fd and closes on drop).
    pub fn open_path(path: &Path) -> Result<Self> {
        let f = File::open(path).map_err(|e| {
            EngineError::invalid(format!("zip open '{}' failed: {e}", path.display()))
        })?;
        let len = f.metadata().map(|m| m.len() as i64).unwrap_or(0);
        Self::open_inner(ManuallyDrop::new(f), true, len)
    }

    fn open_inner(mut file: ManuallyDrop<File>, owns_fd: bool, file_len: i64) -> Result<Self> {
        let resolved_len = Self::resolve_file_len(&mut file, file_len);
        let len = match resolved_len {
            Ok(v) if v >= 22 => v,
            Ok(_) => {
                if owns_fd {
                    unsafe { ManuallyDrop::drop(&mut file) };
                }
                return Err(EngineError::invalid(
                    "zip: file too small to contain EOCD (< 22 bytes)",
                ));
            }
            Err(e) => {
                if owns_fd {
                    unsafe { ManuallyDrop::drop(&mut file) };
                }
                return Err(e);
            }
        };

        let parsed = Self::parse_central_directory(&file, len);
        match parsed {
            Ok((frames, audio, diag_sample_names, used_fallback_dng_match)) => Ok(Self {
                file,
                owns_fd,
                file_len: len,
                frames,
                audio,
                diag_sample_names,
                used_fallback_dng_match,
            }),
            Err(e) => {
                if owns_fd {
                    unsafe { ManuallyDrop::drop(&mut file) };
                }
                Err(e)
            }
        }
    }

    fn resolve_file_len(file: &mut File, hint_len: i64) -> Result<u64> {
        if hint_len > 0 {
            return Ok(hint_len as u64);
        }
        if let Ok(meta) = file.metadata() {
            if meta.len() > 0 {
                return Ok(meta.len());
            }
        }
        if let Ok(end) = file.seek(SeekFrom::End(0)) {
            if end > 0 {
                return Ok(end);
            }
        }
        Err(EngineError::invalid("zip: unable to determine file length"))
    }

    #[allow(clippy::type_complexity)]
    fn parse_central_directory(
        file: &File,
        file_len: u64,
    ) -> Result<(Vec<DngZipEntry>, Option<DngZipEntry>, Vec<String>, bool)> {
        // 1. Scan tail <= 64 KiB for End of Central Directory (0x06054b50).
        let tail_len = file_len.min(65_557) as usize; // 22 + 65535 max comment
        let tail_off = file_len - tail_len as u64;
        let mut tail = vec![0u8; tail_len];
        read_exact_at(file, tail_off, &mut tail)?;

        let mut eocd_pos_in_tail: Option<usize> = None;
        let mut pos = tail_len - 22;
        loop {
            if rd32(&tail, pos) == SIG_EOCD {
                let comment_len = rd16(&tail, pos + 20) as u64;
                let abs_eocd = tail_off + pos as u64;
                if abs_eocd + 22 + comment_len == file_len {
                    eocd_pos_in_tail = Some(pos);
                    break;
                }
            }
            if pos == 0 {
                break;
            }
            pos -= 1;
        }
        let eocd_rel = eocd_pos_in_tail
            .ok_or_else(|| EngineError::invalid("zip: EOCD signature not found"))?;
        let eocd_abs = tail_off + eocd_rel as u64;
        let eocd = &tail[eocd_rel..eocd_rel + 22];

        let mut total_entries = rd16(eocd, 10) as u64;
        let mut cd_size = rd32(eocd, 12) as u64;
        let mut cd_off = rd32(eocd, 16) as u64;

        // 2. ZIP64 EOCD Locator & ZIP64 EOCD when any 16/32-bit field hits sentinel.
        if total_entries == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_off == 0xFFFF_FFFF {
            if eocd_abs < 20 {
                return Err(EngineError::invalid(
                    "zip64: file too small for ZIP64 EOCD locator",
                ));
            }
            let mut loc = [0u8; 20];
            read_exact_at(file, eocd_abs - 20, &mut loc)?;
            if rd32(&loc, 0) != SIG_ZIP64_LOC {
                return Err(EngineError::invalid(
                    "zip64: invalid ZIP64 EOCD locator signature",
                ));
            }
            let z64_off = rd64(&loc, 8);
            let z64_end = z64_off
                .checked_add(56)
                .ok_or_else(|| EngineError::invalid("zip64: EOCD offset overflow"))?;
            if z64_end > file_len {
                return Err(EngineError::invalid("zip64: EOCD offset out of bounds"));
            }
            let mut z64 = [0u8; 56];
            read_exact_at(file, z64_off, &mut z64)?;
            if rd32(&z64, 0) != SIG_ZIP64_EOCD {
                return Err(EngineError::invalid("zip64: invalid ZIP64 EOCD signature"));
            }
            total_entries = rd64(&z64, 32);
            cd_size = rd64(&z64, 40);
            cd_off = rd64(&z64, 48);
        }

        if cd_size > MAX_CD_SIZE {
            return Err(EngineError::nomem(format!(
                "zip: central directory too large ({cd_size} bytes > {MAX_CD_SIZE})"
            )));
        }
        let cd_end = cd_off
            .checked_add(cd_size)
            .ok_or_else(|| EngineError::invalid("zip: central directory offset overflow"))?;
        if cd_end > file_len {
            return Err(EngineError::invalid(
                "zip: central directory exceeds file length",
            ));
        }

        // 3. Parse every Central Directory header strictly (no silent truncation!).
        let cd_len = usize::try_from(cd_size)
            .map_err(|_| EngineError::nomem("zip: central directory exceeds addressable memory"))?;
        let mut cd = Vec::new();
        cd.try_reserve_exact(cd_len)
            .map_err(|_| EngineError::nomem("zip: out of memory allocating central directory"))?;
        cd.resize(cd_len, 0);
        read_exact_at(file, cd_off, &mut cd)?;

        let mut primary: Vec<DngZipEntry> = Vec::new();
        let mut fallback: Vec<DngZipEntry> = Vec::new();
        let mut audio: Option<DngZipEntry> = None;
        let mut diag_sample_names: Vec<String> = Vec::with_capacity(8);

        let mut cur = 0usize;
        let mut parsed_entries = 0u64;
        while cur < cd.len() {
            if cd.len() - cur < 46 {
                return Err(EngineError::invalid(
                    "zip: truncated central directory entry header",
                ));
            }
            if rd32(&cd, cur) != SIG_CD_HEADER {
                return Err(EngineError::invalid(format!(
                    "zip: invalid central directory signature at offset {}",
                    cd_off + cur as u64
                )));
            }
            let method = rd16(&cd, cur + 10);
            let crc = rd32(&cd, cur + 16);
            let csize32 = rd32(&cd, cur + 20);
            let usize32 = rd32(&cd, cur + 24);
            let nlen = rd16(&cd, cur + 28) as usize;
            let xlen = rd16(&cd, cur + 30) as usize;
            let clen = rd16(&cd, cur + 32) as usize;
            let lho32 = rd32(&cd, cur + 42);

            let entry_end = cur
                .checked_add(46)
                .and_then(|v| v.checked_add(nlen))
                .and_then(|v| v.checked_add(xlen))
                .and_then(|v| v.checked_add(clen))
                .ok_or_else(|| EngineError::invalid("zip: CD entry size overflow"))?;
            if entry_end > cd.len() {
                return Err(EngineError::invalid(
                    "zip: central directory entry exceeds CD bounds",
                ));
            }

            let name_bytes = &cd[cur + 46..cur + 46 + nlen];
            let extra_bytes = &cd[cur + 46 + nlen..cur + 46 + nlen + xlen];
            cur = entry_end;
            parsed_entries += 1;

            if nlen == 0 {
                continue;
            }
            let name = String::from_utf8_lossy(name_bytes).into_owned();
            if diag_sample_names.len() < 8 {
                diag_sample_names.push(name.clone());
            }

            let mut csize = csize32 as u64;
            let mut usize_v = usize32 as u64;
            let mut lho = lho32 as u64;

            if csize32 == 0xFFFF_FFFF || usize32 == 0xFFFF_FFFF || lho32 == 0xFFFF_FFFF {
                let mut xp = 0usize;
                while xp + 4 <= extra_bytes.len() {
                    let eid = rd16(extra_bytes, xp);
                    let esz = rd16(extra_bytes, xp + 2) as usize;
                    xp += 4;
                    if xp + esz > extra_bytes.len() {
                        break;
                    }
                    if eid == 0x0001 {
                        let zf = &extra_bytes[xp..xp + esz];
                        let mut zp = 0usize;
                        if usize32 == 0xFFFF_FFFF && zp + 8 <= zf.len() {
                            usize_v = rd64(zf, zp);
                            zp += 8;
                        }
                        if csize32 == 0xFFFF_FFFF && zp + 8 <= zf.len() {
                            csize = rd64(zf, zp);
                            zp += 8;
                        }
                        if lho32 == 0xFFFF_FFFF && zp + 8 <= zf.len() {
                            lho = rd64(zf, zp);
                        }
                        break;
                    }
                    xp += esz;
                }
            }

            let base = basename_of(&name);
            if is_audio_wav_name(&name) && usize_v > 0 && audio.is_none() {
                audio = Some(DngZipEntry {
                    name,
                    method,
                    csize,
                    usize: usize_v,
                    lho,
                    crc,
                });
                continue;
            }
            if is_primary_dng_frame_name(&name) {
                primary.push(DngZipEntry {
                    name,
                    method,
                    csize,
                    usize: usize_v,
                    lho,
                    crc,
                });
            } else if has_ext_ignore_ascii_case(base, ".dng")
                && !base.starts_with("._")
                && (usize_v > 0 || csize > 0 || method == METHOD_DEFLATE)
            {
                fallback.push(DngZipEntry {
                    name,
                    method,
                    csize,
                    usize: usize_v,
                    lho,
                    crc,
                });
            }
        }

        if total_entries > 0 && parsed_entries < total_entries {
            return Err(EngineError::invalid(format!(
                "zip: central directory ended early ({parsed_entries} < {total_entries} entries)"
            )));
        }

        let used_fallback = primary.is_empty() && !fallback.is_empty();
        let mut frames = if !primary.is_empty() {
            primary
        } else {
            fallback
        };
        frames.sort_by(|a, b| natural_cmp(&a.name, &b.name));
        Ok((frames, audio, diag_sample_names, used_fallback))
    }

    #[inline]
    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }

    #[inline]
    pub fn has_audio(&self) -> bool {
        self.audio.is_some()
    }

    #[inline]
    pub fn entry(&self, idx: usize) -> Option<&DngZipEntry> {
        self.frames.get(idx)
    }

    #[inline]
    pub fn audio_entry(&self) -> Option<&DngZipEntry> {
        self.audio.as_ref()
    }

    pub fn frame_usize(&self, idx: usize) -> Result<usize> {
        let ent = self.frames.get(idx).ok_or_else(|| {
            EngineError::invalid(format!(
                "zip: frame index {idx} out of range (total {})",
                self.frames.len()
            ))
        })?;
        Self::checked_entry_usize(ent)
    }

    pub fn audio_usize(&self) -> Result<usize> {
        let ent = self
            .audio
            .as_ref()
            .ok_or_else(|| EngineError::invalid("zip: no audio.wav entry"))?;
        Self::checked_entry_usize(ent)
    }

    fn checked_entry_usize(ent: &DngZipEntry) -> Result<usize> {
        if ent.usize > MAX_ENTRY_USIZE {
            return Err(EngineError::nomem(format!(
                "zip entry '{}' exceeds 512 MiB limit ({} bytes)",
                ent.name, ent.usize
            )));
        }
        usize::try_from(ent.usize)
            .map_err(|_| EngineError::nomem("zip entry size exceeds addressable memory"))
    }

    /// Thread-safe read & decompress of frame `idx` into caller-provided `dst` (`dst.len() >= usize`).
    pub fn read_frame_into(&self, idx: usize, dst: &mut [u8]) -> Result<usize> {
        let ent = self.frames.get(idx).ok_or_else(|| {
            EngineError::invalid(format!(
                "zip: frame index {idx} out of range (total {})",
                self.frames.len()
            ))
        })?;
        self.read_entry_into(ent, dst, Some(idx + 1))
    }

    /// Convenience allocating read of frame `idx`.
    pub fn read_frame(&self, idx: usize) -> Result<Vec<u8>> {
        let sz = self.frame_usize(idx)?;
        let mut out = Vec::new();
        out.try_reserve_exact(sz)
            .map_err(|_| EngineError::nomem("zip: out of memory allocating frame buffer"))?;
        out.resize(sz, 0);
        self.read_frame_into(idx, &mut out)?;
        Ok(out)
    }

    /// Thread-safe read & decompress of `audio.wav` into caller-provided `dst`.
    pub fn read_audio_into(&self, dst: &mut [u8]) -> Result<usize> {
        let ent = self
            .audio
            .as_ref()
            .ok_or_else(|| EngineError::invalid("zip: no audio.wav entry"))?;
        self.read_entry_into(ent, dst, None)
    }

    /// Convenience allocating read of `audio.wav`.
    pub fn read_audio(&self) -> Result<Vec<u8>> {
        let sz = self.audio_usize()?;
        let mut out = Vec::new();
        out.try_reserve_exact(sz)
            .map_err(|_| EngineError::nomem("zip: out of memory allocating audio buffer"))?;
        out.resize(sz, 0);
        self.read_audio_into(&mut out)?;
        Ok(out)
    }

    fn read_entry_into(
        &self,
        ent: &DngZipEntry,
        dst: &mut [u8],
        frame_no_1based: Option<usize>,
    ) -> Result<usize> {
        let label = match frame_no_1based {
            Some(n) => format!("zip 第 {n} 帧({})", ent.name),
            None => format!("zip 音频({})", ent.name),
        };
        let expect_usize = Self::checked_entry_usize(ent)?;
        if dst.len() < expect_usize {
            return Err(EngineError::invalid(format!(
                "{label}: destination buffer {} < required {expect_usize}",
                dst.len()
            )));
        }

        // Read 30-byte Local File Header to locate actual payload start.
        let lfh_end = ent.lho.checked_add(30).ok_or_else(|| {
            EngineError::invalid(format!("{label}: local header offset overflow"))
        })?;
        if lfh_end > self.file_len {
            return Err(EngineError::invalid(format!(
                "{label}: local header out of bounds"
            )));
        }
        let mut lfh = [0u8; 30];
        read_exact_at(&self.file, ent.lho, &mut lfh)?;
        if rd32(&lfh, 0) != SIG_LOCAL_HEADER {
            return Err(EngineError::invalid(format!(
                "{label}: bad local header signature"
            )));
        }
        let local_nlen = rd16(&lfh, 26) as u64;
        let local_xlen = rd16(&lfh, 28) as u64;
        let data_off = lfh_end
            .checked_add(local_nlen)
            .and_then(|v| v.checked_add(local_xlen))
            .ok_or_else(|| EngineError::invalid(format!("{label}: data offset overflow")))?;
        let data_end = data_off
            .checked_add(ent.csize)
            .ok_or_else(|| EngineError::invalid(format!("{label}: compressed range overflow")))?;
        if data_end > self.file_len {
            return Err(EngineError::invalid(format!(
                "{label}: compressed data exceeds file length"
            )));
        }

        let out_slice = &mut dst[..expect_usize];
        match ent.method {
            METHOD_STORE => {
                if ent.csize != ent.usize {
                    return Err(EngineError::invalid(format!(
                        "{label}: STORE csize ({}) != usize ({})",
                        ent.csize, ent.usize
                    )));
                }
                read_exact_at(&self.file, data_off, out_slice)?;
            }
            METHOD_DEFLATE => {
                let mut reader = DeflateBitReader::from_file(&self.file, data_off, ent.csize);
                let produced = inflate_raw_reader(&mut reader, out_slice)
                    .map_err(|e| EngineError::invalid(format!("{label}解压失败: {e}")))?;
                if produced != expect_usize {
                    return Err(EngineError::invalid(format!(
                        "{label}解压失败: size mismatch (got {produced}, expected {expect_usize})"
                    )));
                }
                let consumed = reader.consumed_bytes();
                if consumed != ent.csize {
                    return Err(EngineError::invalid(format!(
                        "{label}解压失败: trailing compressed bytes (consumed {consumed} != csize {})",
                        ent.csize
                    )));
                }
            }
            other => {
                return Err(EngineError::unsupported(format!(
                    "{label}: unsupported ZIP compression method {other} (only STORE=0, DEFLATE=8)"
                )));
            }
        }

        // Strict IEEE 802.3 CRC-32 check (matches `dngzip.cpp` R12-6).
        let actual_crc = crc32_ieee(out_slice);
        if actual_crc != ent.crc {
            return Err(EngineError::invalid(format!(
                "{label}解压失败: CRC-32 mismatch (got 0x{actual_crc:08X}, expected 0x{:08X})",
                ent.crc
            )));
        }
        Ok(expect_usize)
    }
}

// ===========================================================================
// Fast Slice-by-4 IEEE 802.3 CRC-32 (4 KiB static table, zero external deps)
// ===========================================================================

fn crc32_tables() -> &'static [[u32; 256]; 4] {
    static TABLES: OnceLock<Box<[[u32; 256]; 4]>> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut t = Box::new([[0u32; 256]; 4]);
        for (i, slot) in t[0].iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if (c & 1) != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *slot = c;
        }
        for i in 0..256usize {
            let mut c = t[0][i];
            for k in 1..4 {
                c = t[0][(c & 0xFF) as usize] ^ (c >> 8);
                t[k][i] = c;
            }
        }
        t
    })
}

/// Compute standard IEEE 802.3 CRC-32 (same polynomial as zlib / PKZIP).
pub fn crc32_ieee(data: &[u8]) -> u32 {
    let t = crc32_tables();
    let mut crc = !0u32;
    let mut chunks = data.chunks_exact(4);
    for ch in &mut chunks {
        let w = u32::from_le_bytes([ch[0], ch[1], ch[2], ch[3]]) ^ crc;
        crc = t[3][(w & 0xFF) as usize]
            ^ t[2][((w >> 8) & 0xFF) as usize]
            ^ t[1][((w >> 16) & 0xFF) as usize]
            ^ t[0][(w >> 24) as usize];
    }
    for &b in chunks.remainder() {
        crc = t[0][((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

// ===========================================================================
// Pure-Rust RFC 1951 Raw DEFLATE Decoder (9-bit L1 LUT + streaming reader)
// ===========================================================================

const INFLATE_LUT_BITS: u32 = 9;
const INFLATE_LUT_SIZE: usize = 1 << INFLATE_LUT_BITS;
const INFLATE_LUT_MASK: u64 = (INFLATE_LUT_SIZE as u64) - 1;
const MAX_CODE_BITS: usize = 15;

const CL_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

#[inline]
fn reverse_bits(mut code: u32, len: u32) -> usize {
    let mut rev = 0u32;
    for _ in 0..len {
        rev = (rev << 1) | (code & 1);
        code >>= 1;
    }
    rev as usize
}

/// Canonical Huffman table with 9-bit LSB-first fast lookup + exact slow path for 10..=15-bit codes.
struct InflateHuff {
    /// Entry: `(sym << 4) | len` (`len == 0` -> miss/long code).
    fast_lut: [u32; INFLATE_LUT_SIZE],
    /// Canonical counts per length `1..=15` (for slow path).
    counts: [u16; MAX_CODE_BITS + 1],
    /// First canonical MSB-first code at each length `1..=15`.
    first_code: [i32; MAX_CODE_BITS + 1],
    /// Offset into `symbols` for first code of length `1..=15`.
    first_sym: [u16; MAX_CODE_BITS + 1],
    /// Symbols sorted by `(bit_length, symbol_value)`.
    symbols: Vec<u16>,
}

impl InflateHuff {
    fn build(lengths: &[u8]) -> Result<Self> {
        let mut counts = [0u16; MAX_CODE_BITS + 1];
        for &len in lengths {
            let l = len as usize;
            if l > MAX_CODE_BITS {
                return Err(EngineError::invalid("deflate: code length > 15"));
            }
            if l > 0 {
                counts[l] += 1;
            }
        }

        // Check oversubscription (allow empty/incomplete per RFC 1951 e.g. 0- or 1-code dist tree).
        let mut left = 1i32;
        for &c in &counts[1..=MAX_CODE_BITS] {
            left = (left << 1) - c as i32;
            if left < 0 {
                return Err(EngineError::invalid("deflate: oversubscribed Huffman tree"));
            }
        }

        let mut first_code = [0i32; MAX_CODE_BITS + 1];
        let mut first_sym = [0u16; MAX_CODE_BITS + 1];
        let mut next_code = [0u32; MAX_CODE_BITS + 1];
        let mut code = 0u32;
        let mut total_syms = 0u16;
        for bits in 1..=MAX_CODE_BITS {
            first_code[bits] = code as i32;
            first_sym[bits] = total_syms;
            next_code[bits] = code;
            total_syms += counts[bits];
            code = (code + counts[bits] as u32) << 1;
        }

        let mut offsets = first_sym;
        let mut symbols = vec![0u16; total_syms as usize];
        let mut fast_lut = [0u32; INFLATE_LUT_SIZE];

        for (sym, &len) in lengths.iter().enumerate() {
            let l = len as usize;
            if l == 0 {
                continue;
            }
            let c = next_code[l];
            next_code[l] += 1;
            let idx = offsets[l] as usize;
            offsets[l] += 1;
            symbols[idx] = sym as u16;

            if l <= INFLATE_LUT_BITS as usize {
                let rev = reverse_bits(c, l as u32);
                let step = 1usize << l;
                let entry = ((sym as u32) << 4) | (l as u32);
                let mut pos = rev;
                while pos < INFLATE_LUT_SIZE {
                    fast_lut[pos] = entry;
                    pos += step;
                }
            }
        }

        Ok(Self {
            fast_lut,
            counts,
            first_code,
            first_sym,
            symbols,
        })
    }

    fn fixed_litlen() -> Self {
        let mut lens = [0u8; 288];
        for slot in &mut lens[0..=143] {
            *slot = 8;
        }
        for slot in &mut lens[144..=255] {
            *slot = 9;
        }
        for slot in &mut lens[256..=279] {
            *slot = 7;
        }
        for slot in &mut lens[280..=287] {
            *slot = 8;
        }
        Self::build(&lens).expect("fixed lit/len table is valid")
    }

    fn fixed_dist() -> Self {
        let lens = [5u8; 32];
        Self::build(&lens).expect("fixed dist table is valid")
    }
}

enum BitSource<'a> {
    Slice {
        data: &'a [u8],
        pos: usize,
    },
    File {
        file: &'a File,
        off: u64,
        rem: u64,
        buf: Vec<u8>,
        pos: usize,
        len: usize,
    },
}

struct DeflateBitReader<'a> {
    src: BitSource<'a>,
    bit_buf: u64,
    nbits: u32,
    bytes_fetched: u64,
}

impl<'a> DeflateBitReader<'a> {
    fn from_slice(data: &'a [u8]) -> Self {
        Self {
            src: BitSource::Slice { data, pos: 0 },
            bit_buf: 0,
            nbits: 0,
            bytes_fetched: 0,
        }
    }

    fn from_file(file: &'a File, data_off: u64, csize: u64) -> Self {
        // Clamp in u64 before narrowing to usize so 32-bit targets never truncate >=4 GiB to 0.
        let cap = csize.min(STREAM_BUF_BYTES as u64) as usize;
        Self {
            src: BitSource::File {
                file,
                off: data_off,
                rem: csize,
                buf: vec![0u8; cap],
                pos: 0,
                len: 0,
            },
            bit_buf: 0,
            nbits: 0,
            bytes_fetched: 0,
        }
    }

    fn refill_src_buf(&mut self) -> Result<bool> {
        match &mut self.src {
            BitSource::Slice { data, pos } => Ok(*pos < data.len()),
            BitSource::File {
                file,
                off,
                rem,
                buf,
                pos,
                len,
            } => {
                if *pos < *len {
                    return Ok(true);
                }
                if *rem == 0 {
                    return Ok(false);
                }
                let want = (*rem).min(buf.len() as u64) as usize;
                if want == 0 {
                    return Ok(false);
                }
                read_exact_at(file, *off, &mut buf[..want])?;
                *off += want as u64;
                *rem -= want as u64;
                *pos = 0;
                *len = want;
                Ok(true)
            }
        }
    }

    #[inline(always)]
    fn fill(&mut self) -> Result<()> {
        while self.nbits <= 56 {
            let byte = match &mut self.src {
                BitSource::Slice { data, pos } => {
                    if *pos + 4 <= data.len() && self.nbits <= 32 {
                        let w = u32::from_le_bytes([
                            data[*pos],
                            data[*pos + 1],
                            data[*pos + 2],
                            data[*pos + 3],
                        ]);
                        self.bit_buf |= (w as u64) << self.nbits;
                        self.nbits += 32;
                        *pos += 4;
                        self.bytes_fetched += 4;
                        continue;
                    }
                    if *pos >= data.len() {
                        break;
                    }
                    let b = data[*pos];
                    *pos += 1;
                    b
                }
                BitSource::File {
                    buf, pos, len, rem, ..
                } => {
                    if *pos + 4 <= *len && self.nbits <= 32 {
                        let w = u32::from_le_bytes([
                            buf[*pos],
                            buf[*pos + 1],
                            buf[*pos + 2],
                            buf[*pos + 3],
                        ]);
                        self.bit_buf |= (w as u64) << self.nbits;
                        self.nbits += 32;
                        *pos += 4;
                        self.bytes_fetched += 4;
                        continue;
                    }
                    if *pos >= *len {
                        if *rem == 0 {
                            break;
                        }
                        if !self.refill_src_buf()? {
                            break;
                        }
                        continue;
                    }
                    let b = buf[*pos];
                    *pos += 1;
                    b
                }
            };
            self.bit_buf |= (byte as u64) << self.nbits;
            self.nbits += 8;
            self.bytes_fetched += 1;
        }
        Ok(())
    }

    #[inline(always)]
    fn read_bits(&mut self, n: u32) -> Result<u32> {
        if n == 0 {
            return Ok(0);
        }
        if self.nbits < n {
            self.fill()?;
            if self.nbits < n {
                return Err(EngineError::invalid("deflate: unexpected EOF reading bits"));
            }
        }
        let val = (self.bit_buf & ((1u64 << n) - 1)) as u32;
        self.bit_buf >>= n;
        self.nbits -= n;
        Ok(val)
    }

    #[inline(always)]
    fn decode_huff(&mut self, table: &InflateHuff) -> Result<u16> {
        if self.nbits < INFLATE_LUT_BITS {
            self.fill()?;
        }
        let idx = (self.bit_buf & INFLATE_LUT_MASK) as usize;
        // SAFETY: `idx` is masked to `< INFLATE_LUT_SIZE`.
        let entry = unsafe { *table.fast_lut.get_unchecked(idx) };
        let len = entry & 0xF;
        if len != 0 && len <= self.nbits {
            self.bit_buf >>= len;
            self.nbits -= len;
            return Ok((entry >> 4) as u16);
        }
        self.decode_huff_slow(table)
    }

    #[cold]
    fn decode_huff_slow(&mut self, table: &InflateHuff) -> Result<u16> {
        let mut code = 0i32;
        for bits in 1..=MAX_CODE_BITS {
            code = (code << 1) | (self.read_bits(1)? as i32);
            let cnt = table.counts[bits] as i32;
            let first = table.first_code[bits];
            if code >= first && code - first < cnt {
                let sym_i = table.first_sym[bits] as usize + (code - first) as usize;
                return Ok(table.symbols[sym_i]);
            }
        }
        Err(EngineError::invalid("deflate: invalid Huffman code"))
    }

    fn align_to_byte(&mut self) {
        let drop = self.nbits & 7;
        self.bit_buf >>= drop;
        self.nbits -= drop;
    }

    fn read_aligned_bytes(&mut self, dst: &mut [u8]) -> Result<()> {
        self.align_to_byte();
        let mut out_pos = 0usize;
        // Drain whole bytes already buffered in `bit_buf`.
        while out_pos < dst.len() && self.nbits >= 8 {
            dst[out_pos] = (self.bit_buf & 0xFF) as u8;
            self.bit_buf >>= 8;
            self.nbits -= 8;
            out_pos += 1;
        }
        // Bulk copy remaining directly from source.
        while out_pos < dst.len() {
            match &mut self.src {
                BitSource::Slice { data, pos } => {
                    let take = (dst.len() - out_pos).min(data.len() - *pos);
                    if take == 0 {
                        return Err(EngineError::invalid(
                            "deflate: unexpected EOF in stored block",
                        ));
                    }
                    dst[out_pos..out_pos + take].copy_from_slice(&data[*pos..*pos + take]);
                    *pos += take;
                    self.bytes_fetched += take as u64;
                    out_pos += take;
                }
                BitSource::File {
                    file,
                    off,
                    rem,
                    buf,
                    pos,
                    len,
                } => {
                    if *pos < *len {
                        let take = (dst.len() - out_pos).min(*len - *pos);
                        dst[out_pos..out_pos + take].copy_from_slice(&buf[*pos..*pos + take]);
                        *pos += take;
                        self.bytes_fetched += take as u64;
                        out_pos += take;
                    } else {
                        let need = dst.len() - out_pos;
                        if (need as u64) > *rem {
                            return Err(EngineError::invalid(
                                "deflate: unexpected EOF in stored block",
                            ));
                        }
                        read_exact_at(file, *off, &mut dst[out_pos..])?;
                        *off += need as u64;
                        *rem -= need as u64;
                        self.bytes_fetched += need as u64;
                        out_pos = dst.len();
                    }
                }
            }
        }
        Ok(())
    }

    /// Exact number of compressed bytes consumed once the final block's trailing padding bits are discarded.
    fn consumed_bytes(&mut self) -> u64 {
        self.align_to_byte();
        self.bytes_fetched - (self.nbits / 8) as u64
    }
}

/// Decompress a raw RFC 1951 DEFLATE byte slice directly into `dst`.
/// Returns exact number of produced bytes (and rejects truncated/trailing garbage).
pub fn inflate_raw_slice(src: &[u8], dst: &mut [u8]) -> Result<usize> {
    let mut reader = DeflateBitReader::from_slice(src);
    let produced = inflate_raw_reader(&mut reader, dst)?;
    let consumed = reader.consumed_bytes() as usize;
    if consumed != src.len() {
        return Err(EngineError::invalid(format!(
            "deflate: trailing compressed bytes (consumed {consumed} != {})",
            src.len()
        )));
    }
    Ok(produced)
}

fn inflate_raw_reader(br: &mut DeflateBitReader<'_>, dst: &mut [u8]) -> Result<usize> {
    let mut out_pos = 0usize;
    let mut fixed_tables: Option<(InflateHuff, InflateHuff)> = None;

    loop {
        let bfinal = br.read_bits(1)?;
        let btype = br.read_bits(2)?;

        match btype {
            0 => {
                // Stored (uncompressed) block.
                let mut hdr = [0u8; 4];
                br.read_aligned_bytes(&mut hdr)?;
                let len = u16::from_le_bytes([hdr[0], hdr[1]]) as usize;
                let nlen = u16::from_le_bytes([hdr[2], hdr[3]]);
                if (len as u16) != !nlen {
                    return Err(EngineError::invalid(
                        "deflate: stored block LEN/NLEN mismatch",
                    ));
                }
                if out_pos + len > dst.len() {
                    return Err(EngineError::invalid(
                        "deflate: stored block overflows expected uncompressed size",
                    ));
                }
                br.read_aligned_bytes(&mut dst[out_pos..out_pos + len])?;
                out_pos += len;
            }
            1 | 2 => {
                let dyn_tables: Option<(InflateHuff, InflateHuff)> = if btype == 2 {
                    let hlit = br.read_bits(5)? as usize + 257;
                    let hdist = br.read_bits(5)? as usize + 1;
                    let hclen = br.read_bits(4)? as usize + 4;
                    if hlit > 286 || hdist > 30 {
                        return Err(EngineError::invalid(
                            "deflate: dynamic Huffman HLIT/HDIST out of range",
                        ));
                    }
                    let mut cl_lens = [0u8; 19];
                    for &slot in &CL_ORDER[..hclen] {
                        cl_lens[slot] = br.read_bits(3)? as u8;
                    }
                    let cl_huff = InflateHuff::build(&cl_lens)?;
                    let total_codes = hlit + hdist;
                    let mut lens = vec![0u8; total_codes];
                    let mut idx = 0usize;
                    while idx < total_codes {
                        let sym = br.decode_huff(&cl_huff)?;
                        match sym {
                            0..=15 => {
                                lens[idx] = sym as u8;
                                idx += 1;
                            }
                            16 => {
                                if idx == 0 {
                                    return Err(EngineError::invalid(
                                        "deflate: repeat code 16 with no previous length",
                                    ));
                                }
                                let rep = br.read_bits(2)? as usize + 3;
                                let prev = lens[idx - 1];
                                if idx + rep > total_codes {
                                    return Err(EngineError::invalid(
                                        "deflate: repeat code 16 overflows lengths",
                                    ));
                                }
                                lens[idx..idx + rep].fill(prev);
                                idx += rep;
                            }
                            17 => {
                                let rep = br.read_bits(3)? as usize + 3;
                                if idx + rep > total_codes {
                                    return Err(EngineError::invalid(
                                        "deflate: repeat code 17 overflows lengths",
                                    ));
                                }
                                idx += rep; // already zeroed
                            }
                            18 => {
                                let rep = br.read_bits(7)? as usize + 11;
                                if idx + rep > total_codes {
                                    return Err(EngineError::invalid(
                                        "deflate: repeat code 18 overflows lengths",
                                    ));
                                }
                                idx += rep; // already zeroed
                            }
                            _ => {
                                return Err(EngineError::invalid(
                                    "deflate: invalid code-length symbol",
                                ));
                            }
                        }
                    }
                    if lens[256] == 0 {
                        return Err(EngineError::invalid(
                            "deflate: dynamic block missing EOB (symbol 256)",
                        ));
                    }
                    let lit_huff = InflateHuff::build(&lens[..hlit])?;
                    let dist_huff = InflateHuff::build(&lens[hlit..])?;
                    Some((lit_huff, dist_huff))
                } else {
                    if fixed_tables.is_none() {
                        fixed_tables =
                            Some((InflateHuff::fixed_litlen(), InflateHuff::fixed_dist()));
                    }
                    None
                };

                let (lit_huff, dist_huff) = match dyn_tables.as_ref() {
                    Some((l, d)) => (l, d),
                    None => {
                        let (l, d) = fixed_tables.as_ref().unwrap();
                        (l, d)
                    }
                };

                loop {
                    let sym = br.decode_huff(lit_huff)?;
                    if sym < 256 {
                        if out_pos >= dst.len() {
                            return Err(EngineError::invalid(
                                "deflate: literal overflows expected uncompressed size",
                            ));
                        }
                        dst[out_pos] = sym as u8;
                        out_pos += 1;
                    } else if sym == 256 {
                        break;
                    } else {
                        let li = (sym - 257) as usize;
                        if li >= LEN_BASE.len() {
                            return Err(EngineError::invalid(format!(
                                "deflate: illegal length symbol {sym}"
                            )));
                        }
                        let len =
                            LEN_BASE[li] as usize + br.read_bits(LEN_EXTRA[li] as u32)? as usize;
                        let di = br.decode_huff(dist_huff)? as usize;
                        if di >= DIST_BASE.len() {
                            return Err(EngineError::invalid(format!(
                                "deflate: illegal distance symbol {di}"
                            )));
                        }
                        let dist =
                            DIST_BASE[di] as usize + br.read_bits(DIST_EXTRA[di] as u32)? as usize;
                        if dist == 0 || dist > out_pos {
                            return Err(EngineError::invalid(format!(
                                "deflate: distance {dist} exceeds history {out_pos}"
                            )));
                        }
                        if out_pos + len > dst.len() {
                            return Err(EngineError::invalid(
                                "deflate: match overflows expected uncompressed size",
                            ));
                        }
                        let src_start = out_pos - dist;
                        if dist >= len {
                            dst.copy_within(src_start..src_start + len, out_pos);
                        } else if dist == 1 {
                            let val = dst[src_start];
                            dst[out_pos..out_pos + len].fill(val);
                        } else {
                            // Overlapping run: double-copy in chunks of `dist`.
                            let mut copied = 0usize;
                            while copied < len {
                                let step = (len - copied).min(dist + copied);
                                dst.copy_within(src_start..src_start + step, out_pos + copied);
                                copied += step;
                            }
                        }
                        out_pos += len;
                    }
                }
            }
            _ => {
                return Err(EngineError::invalid("deflate: reserved block type 3"));
            }
        }

        if bfinal != 0 {
            break;
        }
    }

    Ok(out_pos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::io::AsRawFd;

    #[test]
    fn crc32_matches_known_ieee_vectors() {
        assert_eq!(crc32_ieee(b""), 0x0000_0000);
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
        assert_eq!(
            crc32_ieee(b"The quick brown fox jumps over the lazy dog"),
            0x414F_A339
        );
    }

    #[test]
    fn natural_sort_orders_frame_numbers_correctly() {
        let mut names = vec![
            "raw/frame-00010.dng",
            "raw/frame-2.dng",
            "raw/frame-00001.dng",
            "raw/frame-100.dng",
            "raw/frame-010.dng",
            "raw/frame-10.dng",
        ];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            names,
            vec![
                "raw/frame-00001.dng",
                "raw/frame-2.dng",
                "raw/frame-10.dng",
                "raw/frame-010.dng",
                "raw/frame-00010.dng",
                "raw/frame-100.dng",
            ]
        );
    }

    #[test]
    fn inflate_stored_fixed_and_dynamic_blocks_match_python_zlib() {
        // Test 1: Stored block (empty + non-empty)
        let mut stored = Vec::new();
        stored.push(0x01); // bfinal=1, btype=0
        let msg = b"Hello stored RFC 1951 block!";
        let len = msg.len() as u16;
        stored.extend_from_slice(&len.to_le_bytes());
        stored.extend_from_slice(&(!len).to_le_bytes());
        stored.extend_from_slice(msg);
        let mut out = vec![0u8; msg.len()];
        assert_eq!(inflate_raw_slice(&stored, &mut out).unwrap(), msg.len());
        assert_eq!(&out, msg);

        // Test 2: Real python zlib raw DEFLATE across compressible, random, and >64 KiB payloads
        // (exercises fixed Huffman, dynamic Huffman, overlapping matches, and >32 KiB window!).
        let mut payload = Vec::with_capacity(140_000);
        // Repeating run (dist=1), overlapping pattern (dist=3), long window match, and high-entropy tail.
        payload.extend(std::iter::repeat(0x5Au8).take(12_000));
        for i in 0..25_000usize {
            payload.push(b"ABC"[i % 3]);
        }
        let mut lcg = 0x1234_5678u32;
        for _ in 0..50_000 {
            lcg = lcg.wrapping_mul(1664525).wrapping_add(1013904223);
            payload.push((lcg >> 24) as u8);
        }
        // Repeat a 16 KiB slice from >30 KiB earlier!
        let earlier = payload[1000..17_384].to_vec();
        payload.extend_from_slice(&earlier);

        // Compress with system python3 zlib (wbits=-15, raw DEFLATE) if available;
        // always verify fixed-Huffman handcrafted vector as well.
        let fixed_hello: &[u8] = &[
            0xf3, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0x08, 0xcf, 0x2f, 0xca, 0x49, 0x01, 0x00,
        ];
        let mut hello_out = vec![0u8; 11];
        assert_eq!(inflate_raw_slice(fixed_hello, &mut hello_out).unwrap(), 11);
        assert_eq!(&hello_out, b"Hello World");

        let tmp = std::env::temp_dir().join(format!("prf_deflate_test_{}.bin", std::process::id()));
        let tmp_z =
            std::env::temp_dir().join(format!("prf_deflate_test_{}.raw", std::process::id()));
        std::fs::write(&tmp, &payload).unwrap();
        let py = std::process::Command::new("python3")
            .arg("-c")
            .arg("import sys, zlib; d=open(sys.argv[1],'rb').read(); c=zlib.compressobj(6,zlib.DEFLATED,-15); open(sys.argv[2],'wb').write(c.compress(d)+c.flush())")
            .arg(&tmp)
            .arg(&tmp_z)
            .status();
        if let Ok(st) = py {
            if st.success() {
                let comp = std::fs::read(&tmp_z).unwrap();
                let mut dec = vec![0u8; payload.len()];
                let got = inflate_raw_slice(&comp, &mut dec).expect("inflate python raw deflate");
                assert_eq!(got, payload.len());
                assert_eq!(dec, payload);
            }
        }
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(&tmp_z);
    }

    fn build_synthetic_zip(entries: &[(&str, u16, &[u8], &[u8])], force_zip64: bool) -> Vec<u8> {
        let mut zip = Vec::new();
        let mut cd = Vec::new();
        for &(name, method, raw_payload, stored_payload) in entries {
            let lho = zip.len() as u64;
            let crc = crc32_ieee(raw_payload);
            let nb = name.as_bytes();
            let csize = stored_payload.len() as u64;
            let usize_v = raw_payload.len() as u64;

            // Local File Header (with 4-byte dummy local extra to verify local_xlen != cd_xlen!)
            zip.extend_from_slice(&SIG_LOCAL_HEADER.to_le_bytes());
            zip.extend_from_slice(&45u16.to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes());
            zip.extend_from_slice(&method.to_le_bytes());
            zip.extend_from_slice(&0u32.to_le_bytes());
            zip.extend_from_slice(&crc.to_le_bytes());
            zip.extend_from_slice(&(csize as u32).to_le_bytes());
            zip.extend_from_slice(&(usize_v as u32).to_le_bytes());
            zip.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            zip.extend_from_slice(&4u16.to_le_bytes()); // local_xlen = 4
            zip.extend_from_slice(nb);
            zip.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]);
            zip.extend_from_slice(stored_payload);

            // Central Directory Header (optionally using ZIP64 0x0001 extra sentinels)
            let mut extra = Vec::new();
            let (c32, u32v, l32) = if force_zip64 {
                extra.extend_from_slice(&0x0001u16.to_le_bytes());
                extra.extend_from_slice(&24u16.to_le_bytes());
                extra.extend_from_slice(&usize_v.to_le_bytes());
                extra.extend_from_slice(&csize.to_le_bytes());
                extra.extend_from_slice(&lho.to_le_bytes());
                (0xFFFF_FFFFu32, 0xFFFF_FFFFu32, 0xFFFF_FFFFu32)
            } else {
                (csize as u32, usize_v as u32, lho as u32)
            };
            cd.extend_from_slice(&SIG_CD_HEADER.to_le_bytes());
            cd.extend_from_slice(&45u16.to_le_bytes());
            cd.extend_from_slice(&45u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&method.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&c32.to_le_bytes());
            cd.extend_from_slice(&u32v.to_le_bytes());
            cd.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            cd.extend_from_slice(&(extra.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&l32.to_le_bytes());
            cd.extend_from_slice(nb);
            cd.extend_from_slice(&extra);
        }

        let cd_off = zip.len() as u64;
        let cd_size = cd.len() as u64;
        let count = entries.len() as u64;
        zip.extend_from_slice(&cd);

        if force_zip64 {
            let z64_off = zip.len() as u64;
            zip.extend_from_slice(&SIG_ZIP64_EOCD.to_le_bytes());
            zip.extend_from_slice(&44u64.to_le_bytes());
            zip.extend_from_slice(&45u16.to_le_bytes());
            zip.extend_from_slice(&45u16.to_le_bytes());
            zip.extend_from_slice(&0u32.to_le_bytes());
            zip.extend_from_slice(&0u32.to_le_bytes());
            zip.extend_from_slice(&count.to_le_bytes());
            zip.extend_from_slice(&count.to_le_bytes());
            zip.extend_from_slice(&cd_size.to_le_bytes());
            zip.extend_from_slice(&cd_off.to_le_bytes());

            zip.extend_from_slice(&SIG_ZIP64_LOC.to_le_bytes());
            zip.extend_from_slice(&0u32.to_le_bytes());
            zip.extend_from_slice(&z64_off.to_le_bytes());
            zip.extend_from_slice(&1u32.to_le_bytes());

            zip.extend_from_slice(&SIG_EOCD.to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes());
            zip.extend_from_slice(&0xFFFFu16.to_le_bytes());
            zip.extend_from_slice(&0xFFFFu16.to_le_bytes());
            zip.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            zip.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes());
        } else {
            zip.extend_from_slice(&SIG_EOCD.to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes());
            zip.extend_from_slice(&(count as u16).to_le_bytes());
            zip.extend_from_slice(&(count as u16).to_le_bytes());
            zip.extend_from_slice(&(cd_size as u32).to_le_bytes());
            zip.extend_from_slice(&(cd_off as u32).to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes());
        }
        zip
    }

    #[test]
    fn zip64_borrowed_fd_store_deflate_audio_and_crc_errors() {
        let f1_raw = b"II*\x00FRAME_ONE_STORED";
        let f2_raw = b"Hello World";
        let f2_deflated: &[u8] = &[
            0xf3, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0x08, 0xcf, 0x2f, 0xca, 0x49, 0x01, 0x00,
        ];
        let wav_raw = b"RIFF\x24\x00\x00\x00WAVEfmt ";

        // Deliberately unsorted order + extra non-frame DNG (ignored when primary matches) + ZIP64!
        let zip_bytes = build_synthetic_zip(
            &[
                ("raw/frame-00010.dng", METHOD_DEFLATE, f2_raw, f2_deflated),
                ("notes/other.dng", METHOD_STORE, b"ignored", b"ignored"),
                ("raw/frame-2.dng", METHOD_STORE, f1_raw, f1_raw),
                ("subdir/AUDIO.WAV", METHOD_STORE, wav_raw, wav_raw),
            ],
            true,
        );
        assert!(is_zip_magic(&zip_bytes));

        let path = std::env::temp_dir().join(format!("prf_z64_test_{}.zip", std::process::id()));
        {
            let mut f = File::create(&path).unwrap();
            f.write_all(&zip_bytes).unwrap();
        }

        // Open with borrowed fd AND file_len == -1 (Android SAF statSize fallback!)
        let f = File::open(&path).unwrap();
        let fd = f.as_raw_fd();
        {
            let zr = unsafe { DngZipReader::open_borrowed_fd(fd, -1) }.expect("open ZIP64");
            assert_eq!(zr.frame_count(), 2);
            assert!(zr.has_audio());
            assert_eq!(zr.entry(0).unwrap().name, "raw/frame-2.dng");
            assert_eq!(zr.entry(1).unwrap().name, "raw/frame-00010.dng");
            assert_eq!(zr.read_frame(0).unwrap(), f1_raw);
            assert_eq!(zr.read_frame(1).unwrap(), f2_raw);
            assert_eq!(zr.read_audio().unwrap(), wav_raw);
        }
        // Borrowed fd MUST still be open after `DngZipReader` drops!
        assert!(f.metadata().is_ok());

        // Test fallback to non-`frame-*` DNGs when no primary names exist.
        let fb_bytes = build_synthetic_zip(
            &[
                ("IMG_0010.DNG", METHOD_STORE, b"ten", b"ten"),
                ("._IMG_0001.DNG", METHOD_STORE, b"junk", b"junk"),
                ("IMG_2.dng", METHOD_STORE, b"two", b"two"),
            ],
            false,
        );
        std::fs::write(&path, &fb_bytes).unwrap();
        let zr_fb = DngZipReader::open_path(&path).expect("open fallback zip");
        assert_eq!(zr_fb.frame_count(), 2);
        assert_eq!(zr_fb.entry(0).unwrap().name, "IMG_2.dng");
        assert_eq!(zr_fb.entry(1).unwrap().name, "IMG_0010.DNG");
        assert_eq!(zr_fb.read_frame(0).unwrap(), b"two");
        assert_eq!(zr_fb.read_frame(1).unwrap(), b"ten");

        // Corrupt 1 byte inside STORE payload -> CRC-32 mismatch must fail cleanly!
        let mut corrupt = fb_bytes;
        let payload_idx = corrupt.windows(3).position(|w| w == b"two").unwrap();
        corrupt[payload_idx] ^= 0xFF;
        std::fs::write(&path, &corrupt).unwrap();
        let zr_bad = DngZipReader::open_path(&path).expect("CD still valid");
        let err = zr_bad.read_frame(0).unwrap_err();
        assert!(
            err.to_string().contains("CRC-32"),
            "expected CRC-32 error, got: {err}"
        );

        let _ = std::fs::remove_file(&path);
    }
}
