//! End-to-end verification of the Rust strip-fused DNG -> ProRes 422 engine
//! against the real `ffmpeg` ProRes decoder & `ffprobe`.

use prf_dng_engine::{
    CubeLut3D, DngColorMode, DngMap, DngQuality, EngineError, PipelineConfig, ProresProfile,
    StripFusedSession,
};
use std::io::Write;
use std::process::Command;

// ---------------------------------------------------------------------------
// Minimal QuickTime MOV wrapper for feeding raw icpf frames to ffmpeg/ffprobe
// ---------------------------------------------------------------------------

fn mov_box(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(8 + payload.len());
    b.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    b.extend_from_slice(tag);
    b.extend_from_slice(payload);
    b
}

fn mov_fullbox(tag: &[u8; 4], ver_flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(4 + payload.len());
    p.extend_from_slice(&ver_flags.to_be_bytes());
    p.extend_from_slice(payload);
    mov_box(tag, &p)
}

fn wrap_mov(frames: &[&[u8]], w: u32, h: u32, fourcc: &[u8; 4]) -> Vec<u8> {
    let mut ftyp_p = Vec::new();
    ftyp_p.extend_from_slice(b"qt  ");
    ftyp_p.extend_from_slice(&0x20050300u32.to_be_bytes());
    ftyp_p.extend_from_slice(b"qt  ");
    let ftyp = mov_box(b"ftyp", &ftyp_p);

    let mdat_off = ftyp.len() + 8;
    let mut mdat_p = Vec::new();
    for f in frames {
        mdat_p.extend_from_slice(f);
    }
    let mdat = mov_box(b"mdat", &mdat_p);

    let timescale = 25u32;
    let dur = frames.len() as u32;

    let mut mvhd_p = Vec::new();
    for v in [0u32, 0, timescale, dur, 0x00010000, 0x01000000] {
        mvhd_p.extend_from_slice(&v.to_be_bytes());
    }
    mvhd_p.extend_from_slice(&[0u8; 8]);
    for v in [0x10000u32, 0, 0, 0, 0x10000, 0, 0, 0, 0x40000000] {
        mvhd_p.extend_from_slice(&v.to_be_bytes());
    }
    mvhd_p.extend_from_slice(&[0u8; 24]);
    mvhd_p.extend_from_slice(&2u32.to_be_bytes());
    let mvhd = mov_fullbox(b"mvhd", 0, &mvhd_p);

    let mut tkhd_p = Vec::new();
    for v in [0u32, 0, 1, 0, dur, 0] {
        tkhd_p.extend_from_slice(&v.to_be_bytes());
    }
    tkhd_p.extend_from_slice(&[0u8; 16]);
    for v in [0x10000u32, 0, 0, 0, 0x10000, 0, 0, 0, 0x40000000] {
        tkhd_p.extend_from_slice(&v.to_be_bytes());
    }
    tkhd_p.extend_from_slice(&(w << 16).to_be_bytes());
    tkhd_p.extend_from_slice(&(h << 16).to_be_bytes());
    let tkhd = mov_fullbox(b"tkhd", 3, &tkhd_p);

    let mut mdhd_p = Vec::new();
    for v in [0u32, 0, timescale, dur] {
        mdhd_p.extend_from_slice(&v.to_be_bytes());
    }
    mdhd_p.extend_from_slice(&0x55c4u16.to_be_bytes());
    mdhd_p.extend_from_slice(&0u16.to_be_bytes());
    let mdhd = mov_fullbox(b"mdhd", 0, &mdhd_p);

    let mut hdlr_p = Vec::new();
    hdlr_p.extend_from_slice(b"mhlrvide");
    hdlr_p.extend_from_slice(&[0u8; 13]);
    let hdlr = mov_fullbox(b"hdlr", 0, &hdlr_p);

    let vmhd = mov_fullbox(b"vmhd", 1, &[0u8; 8]);
    let mut dref_p = Vec::new();
    dref_p.extend_from_slice(&1u32.to_be_bytes());
    dref_p.extend_from_slice(&mov_fullbox(b"alis", 1, &[]));
    let dinf = mov_box(b"dinf", &mov_fullbox(b"dref", 0, &dref_p));

    let mut entry_p = Vec::new();
    entry_p.extend_from_slice(&[0u8; 6]);
    entry_p.extend_from_slice(&1u16.to_be_bytes());
    entry_p.extend_from_slice(&[0u8; 16]);
    entry_p.extend_from_slice(&(w as u16).to_be_bytes());
    entry_p.extend_from_slice(&(h as u16).to_be_bytes());
    entry_p.extend_from_slice(&0x00480000u32.to_be_bytes());
    entry_p.extend_from_slice(&0x00480000u32.to_be_bytes());
    entry_p.extend_from_slice(&0u32.to_be_bytes());
    entry_p.extend_from_slice(&1u16.to_be_bytes());
    entry_p.extend_from_slice(&[0u8; 32]);
    entry_p.extend_from_slice(&24u16.to_be_bytes());
    entry_p.extend_from_slice(&0xFFFFu16.to_be_bytes());
    let mut stsd_p = Vec::new();
    stsd_p.extend_from_slice(&1u32.to_be_bytes());
    stsd_p.extend_from_slice(&mov_box(fourcc, &entry_p));
    let stsd = mov_fullbox(b"stsd", 0, &stsd_p);

    let mut stts_p = Vec::new();
    for v in [1u32, frames.len() as u32, 1] {
        stts_p.extend_from_slice(&v.to_be_bytes());
    }
    let stts = mov_fullbox(b"stts", 0, &stts_p);

    let mut stsc_p = Vec::new();
    for v in [1u32, 1, 1, 1] {
        stsc_p.extend_from_slice(&v.to_be_bytes());
    }
    let stsc = mov_fullbox(b"stsc", 0, &stsc_p);

    let mut stsz_p = Vec::new();
    stsz_p.extend_from_slice(&0u32.to_be_bytes());
    stsz_p.extend_from_slice(&(frames.len() as u32).to_be_bytes());
    for f in frames {
        stsz_p.extend_from_slice(&(f.len() as u32).to_be_bytes());
    }
    let stsz = mov_fullbox(b"stsz", 0, &stsz_p);

    let mut stco_p = Vec::new();
    stco_p.extend_from_slice(&(frames.len() as u32).to_be_bytes());
    let mut cur = mdat_off as u32;
    for f in frames {
        stco_p.extend_from_slice(&cur.to_be_bytes());
        cur += f.len() as u32;
    }
    let stco = mov_fullbox(b"stco", 0, &stco_p);

    let mut stbl_p = Vec::new();
    for b in [&stsd, &stts, &stsc, &stsz, &stco] {
        stbl_p.extend_from_slice(b);
    }
    let stbl = mov_box(b"stbl", &stbl_p);

    let mut minf_p = Vec::new();
    for b in [&vmhd, &dinf, &stbl] {
        minf_p.extend_from_slice(b);
    }
    let minf = mov_box(b"minf", &minf_p);

    let mut mdia_p = Vec::new();
    for b in [&mdhd, &hdlr, &minf] {
        mdia_p.extend_from_slice(b);
    }
    let mdia = mov_box(b"mdia", &mdia_p);

    let mut trak_p = Vec::new();
    trak_p.extend_from_slice(&tkhd);
    trak_p.extend_from_slice(&mdia);
    let trak = mov_box(b"trak", &trak_p);

    let mut moov_p = Vec::new();
    moov_p.extend_from_slice(&mvhd);
    moov_p.extend_from_slice(&trak);
    let moov = mov_box(b"moov", &moov_p);

    let mut out = Vec::new();
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&mdat);
    out.extend_from_slice(&moov);
    out
}

// ---------------------------------------------------------------------------
// Synthetic CinemaDNG generator (Uncompressed 16-bit / 12-bit packed / LJpeg!)
// ---------------------------------------------------------------------------

struct TiffEntrySpec {
    tag: u16,
    typ: u16,
    count: u32,
    bytes: Vec<u8>,
}

fn build_dng(mut entries: Vec<TiffEntrySpec>, payload: &[u8]) -> (Vec<u8>, usize) {
    entries.sort_by_key(|e| e.tag);
    // Layout: [8-byte TIFF hdr][IFD: 2 + N*12 + 4][extra tag values][payload]
    let ifd_off = 8usize;
    let ifd_size = 2 + entries.len() * 12 + 4;
    let mut extra = Vec::new();
    let mut ifd = Vec::with_capacity(ifd_size);
    ifd.extend_from_slice(&(entries.len() as u16).to_le_bytes());

    let extra_base = ifd_off + ifd_size;
    for e in &entries {
        ifd.extend_from_slice(&e.tag.to_le_bytes());
        ifd.extend_from_slice(&e.typ.to_le_bytes());
        ifd.extend_from_slice(&e.count.to_le_bytes());
        if e.bytes.len() <= 4 {
            let mut inline = [0u8; 4];
            inline[..e.bytes.len()].copy_from_slice(&e.bytes);
            ifd.extend_from_slice(&inline);
        } else {
            // Align extra offset to 4 bytes.
            while extra.len() % 4 != 0 {
                extra.push(0);
            }
            let off = (extra_base + extra.len()) as u32;
            ifd.extend_from_slice(&off.to_le_bytes());
            extra.extend_from_slice(&e.bytes);
        }
    }
    ifd.extend_from_slice(&0u32.to_le_bytes()); // next IFD = 0

    while (extra_base + extra.len()) % 16 != 0 {
        extra.push(0);
    }
    let payload_off = extra_base + extra.len();

    let mut out = Vec::with_capacity(payload_off + payload.len());
    out.extend_from_slice(b"II");
    out.extend_from_slice(&42u16.to_le_bytes());
    out.extend_from_slice(&(ifd_off as u32).to_le_bytes());
    out.extend_from_slice(&ifd);
    out.extend_from_slice(&extra);
    out.extend_from_slice(payload);
    (out, payload_off)
}

fn tag_u16(tag: u16, vals: &[u16]) -> TiffEntrySpec {
    let mut b = Vec::with_capacity(vals.len() * 2);
    for &v in vals {
        b.extend_from_slice(&v.to_le_bytes());
    }
    TiffEntrySpec {
        tag,
        typ: 3,
        count: vals.len() as u32,
        bytes: b,
    }
}

fn tag_u32(tag: u16, vals: &[u32]) -> TiffEntrySpec {
    let mut b = Vec::with_capacity(vals.len() * 4);
    for &v in vals {
        b.extend_from_slice(&v.to_le_bytes());
    }
    TiffEntrySpec {
        tag,
        typ: 4,
        count: vals.len() as u32,
        bytes: b,
    }
}

fn tag_bytes(tag: u16, vals: &[u8]) -> TiffEntrySpec {
    TiffEntrySpec {
        tag,
        typ: 1,
        count: vals.len() as u32,
        bytes: vals.to_vec(),
    }
}

fn tag_rationals(tag: u16, vals: &[(u32, u32)]) -> TiffEntrySpec {
    let mut b = Vec::with_capacity(vals.len() * 8);
    for &(n, d) in vals {
        b.extend_from_slice(&n.to_le_bytes());
        b.extend_from_slice(&d.to_le_bytes());
    }
    TiffEntrySpec {
        tag,
        typ: 5,
        count: vals.len() as u32,
        bytes: b,
    }
}

/// Encode a 2-component Lossless JPEG (SOF3, predictor 1, precision=14) matching MotionCam DNGs!
fn encode_ljpeg_2comp(bayer: &[u16], w: usize, h: usize, precision: u8) -> Vec<u8> {
    assert_eq!(w % 2, 0);
    let sof_w = w / 2;
    let mut out = Vec::new();
    // SOI
    out.extend_from_slice(&[0xFF, 0xD8]);
    // SOF3 (length = 8 + 2*3 = 14)
    out.extend_from_slice(&[0xFF, 0xC3, 0x00, 14, precision]);
    out.extend_from_slice(&(h as u16).to_be_bytes());
    out.extend_from_slice(&(sof_w as u16).to_be_bytes());
    out.push(2); // 2 components
    out.extend_from_slice(&[1, 0x11, 0]);
    out.extend_from_slice(&[2, 0x11, 0]);

    // Fixed balanced Huffman table covering categories 0..=16:
    // 16 codes of length 4 (categories 0..=14) + 2 codes of length 5 (15, 16).
    let mut counts = [0u8; 16];
    counts[3] = 15; // 15 codes of length 4 (0000..1110)
    counts[4] = 2; // 2 codes of length 5 (11110, 11111)
    let syms: [u8; 17] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    let mut code_bits = [(0u32, 0u32); 17];
    for (c, slot) in code_bits.iter_mut().enumerate().take(15) {
        *slot = (c as u32, 4);
    }
    code_bits[15] = (0b11110, 5);
    code_bits[16] = (0b11111, 5);

    // DHT (length = 2 + 1 + 16 + 17 = 36)
    out.extend_from_slice(&[0xFF, 0xC4, 0x00, 36, 0x00]);
    out.extend_from_slice(&counts);
    out.extend_from_slice(&syms);

    // SOS (length = 6 + 2*2 = 10)
    out.extend_from_slice(&[0xFF, 0xDA, 0x00, 10, 2, 1, 0x00, 2, 0x00, 1, 0, 0]);

    // Bitstream writer with 0xFF00 byte stuffing.
    let mut acc: u64 = 0;
    let mut nbits: u32 = 0;
    let mut put = |bits: u32, val: u32, dst: &mut Vec<u8>| {
        if bits == 0 {
            return;
        }
        acc = (acc << bits) | ((val as u64) & ((1u64 << bits) - 1));
        nbits += bits;
        while nbits >= 8 {
            nbits -= 8;
            let byte = ((acc >> nbits) & 0xFF) as u8;
            dst.push(byte);
            if byte == 0xFF {
                dst.push(0x00);
            }
        }
    };

    let init_pred = 1i32 << (precision - 1);
    for y in 0..h {
        let mut p0 = if y == 0 {
            init_pred
        } else {
            bayer[(y - 1) * w] as i32
        };
        let mut p1 = if y == 0 {
            init_pred
        } else {
            bayer[(y - 1) * w + 1] as i32
        };
        for x in 0..sof_w {
            let s0 = bayer[y * w + x * 2] as i32;
            let s1 = bayer[y * w + x * 2 + 1] as i32;
            for (s, p) in [(s0, &mut p0), (s1, &mut p1)] {
                let mut diff = (s - *p) & 0xFFFF;
                if diff >= 32768 {
                    diff -= 65536;
                }
                *p = s;
                if diff == 0 {
                    let (cw, cl) = code_bits[0];
                    put(cl, cw, &mut out);
                } else if diff == -32768 {
                    let (cw, cl) = code_bits[16];
                    put(cl, cw, &mut out);
                } else {
                    let mag = diff.unsigned_abs();
                    let ssss = 32 - mag.leading_zeros();
                    let (cw, cl) = code_bits[ssss as usize];
                    put(cl, cw, &mut out);
                    let extra = if diff > 0 {
                        diff as u32
                    } else {
                        ((diff + ((1i32 << ssss) - 1)) as u32) & ((1u32 << ssss) - 1)
                    };
                    put(ssss, extra, &mut out);
                }
            }
        }
    }
    if nbits > 0 {
        let byte = ((acc << (8 - nbits)) & 0xFF) as u8;
        out.push(byte);
        if byte == 0xFF {
            out.push(0x00);
        }
    }
    out.extend_from_slice(&[0xFF, 0xD9]); // EOI
    out
}

/// Build a synthetic MotionCam-style tiled Lossless JPEG DNG (14-bit, RGGB, BlackLevel=64, WhiteLevel=16383).
fn make_synthetic_ljpeg_dng(w: usize, h: usize, bayer: &[u16]) -> Vec<u8> {
    // 4 horizontal tiles across width so parallel tile LJpeg unpack is exercised!
    let tile_w = (w / 2).max(16);
    let tile_h = (h / 2).max(16);
    let tiles_x = w.div_ceil(tile_w);
    let tiles_y = h.div_ceil(tile_h);

    let mut tile_blobs: Vec<Vec<u8>> = Vec::with_capacity(tiles_x * tiles_y);
    for ty in 0..tiles_y {
        for tx in 0..tiles_x {
            let mut tile = vec![0u16; tile_w * tile_h];
            for r in 0..tile_h {
                let sy = (ty * tile_h + r).min(h - 1);
                for c in 0..tile_w {
                    let sx = (tx * tile_w + c).min(w - 1);
                    tile[r * tile_w + c] = bayer[sy * w + sx];
                }
            }
            tile_blobs.push(encode_ljpeg_2comp(&tile, tile_w, tile_h, 14));
        }
    }

    let mut payload = Vec::new();
    let mut rel_offs = Vec::new();
    let mut counts = Vec::new();
    for blob in &tile_blobs {
        rel_offs.push(payload.len() as u32);
        counts.push(blob.len() as u32);
        payload.extend_from_slice(blob);
    }

    // Two-pass offset fixup: build once with placeholder offsets to discover exact payload_off.
    let make_entries = |base: u32| -> Vec<TiffEntrySpec> {
        let abs_offs: Vec<u32> = rel_offs.iter().map(|&o| base + o).collect();
        vec![
            tag_u32(254, &[0]),                              // NewSubfileType = full-res
            tag_u32(256, &[w as u32]),                       // ImageWidth
            tag_u32(257, &[h as u32]),                       // ImageLength
            tag_u16(258, &[14]),                             // BitsPerSample
            tag_u16(259, &[7]),                              // Compression = 7 (Lossless JPEG)
            tag_u16(262, &[32803]),                          // Photometric = CFA
            tag_u16(274, &[6]), // Orientation = 6 (Android MotionCam 90° sensor tag)
            tag_u16(277, &[1]), // SamplesPerPixel = 1
            tag_u32(322, &[tile_w as u32]), // TileWidth
            tag_u32(323, &[tile_h as u32]), // TileLength
            tag_u32(324, &abs_offs), // TileOffsets
            tag_u32(325, &counts), // TileByteCounts
            tag_u16(33421, &[2, 2]), // CFARepeatPatternDim
            tag_bytes(33422, &[0, 1, 1, 2]), // CFAPattern = RGGB
            tag_u16(50713, &[2, 2]), // BlackLevelRepeatDim
            tag_u32(50714, &[64, 64, 64, 64]), // BlackLevel
            tag_u32(50717, &[16383]), // WhiteLevel
            tag_rationals(50728, &[(1, 1), (1, 1), (1, 1)]), // AsShotNeutral = neutral
        ]
    };

    let (_, payload_off) = build_dng(make_entries(0), &[]);
    let (dng, actual_off) = build_dng(make_entries(payload_off as u32), &payload);
    assert_eq!(payload_off, actual_off);
    dng
}

fn make_synthetic_uncompressed_dng(w: usize, h: usize, bayer: &[u16]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(bayer.len() * 2);
    for &v in bayer {
        payload.extend_from_slice(&v.to_le_bytes());
    }
    let make_entries = |base: u32| -> Vec<TiffEntrySpec> {
        vec![
            tag_u32(254, &[0]),
            tag_u32(256, &[w as u32]),
            tag_u32(257, &[h as u32]),
            tag_u16(258, &[16]),
            tag_u16(259, &[1]), // Uncompressed 16-bit LE
            tag_u16(262, &[32803]),
            tag_u32(273, &[base]), // StripOffsets
            tag_u16(274, &[1]),
            tag_u16(277, &[1]),
            tag_u32(278, &[h as u32]),             // RowsPerStrip
            tag_u32(279, &[payload.len() as u32]), // StripByteCounts
            tag_u16(33421, &[2, 2]),
            tag_bytes(33422, &[0, 1, 1, 2]),
            tag_u32(50714, &[0]),
            tag_u32(50717, &[65535]),
            tag_rationals(50728, &[(1, 1), (1, 1), (1, 1)]),
        ]
    };
    let (_, payload_off) = build_dng(make_entries(0), &[]);
    let (dng, actual_off) = build_dng(make_entries(payload_off as u32), &payload);
    assert_eq!(payload_off, actual_off);
    dng
}

/// Decode a MOV file via real `ffmpeg` into `yuv422p10le` u16 planes and assert zero warnings/errors.
fn decode_mov_with_ffmpeg(
    mov: &[u8],
    expect_w: usize,
    expect_h: usize,
) -> (Vec<u16>, Vec<u16>, Vec<u16>) {
    let pid = std::process::id();
    let tid = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("prf_rs_test_{pid}_{tid}.mov"));
    {
        let mut f = std::fs::File::create(&path).expect("create temp mov");
        f.write_all(mov).expect("write temp mov");
    }

    // 1. Verify ffprobe sees valid ProRes yuv422p10le with exact dimensions.
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name,pix_fmt,width,height",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(&path)
        .output()
        .expect("ffprobe failed to spawn");
    assert!(
        probe.status.success(),
        "ffprobe failed: {}",
        String::from_utf8_lossy(&probe.stderr)
    );
    let probe_out = String::from_utf8_lossy(&probe.stdout);
    let lines: Vec<&str> = probe_out.lines().collect();
    assert_eq!(
        lines,
        vec![
            "prores",
            &expect_w.to_string(),
            &expect_h.to_string(),
            "yuv422p10le"
        ],
        "unexpected ffprobe stream metadata: {lines:?}"
    );

    // 2. Decode with ffmpeg and assert zero decoder errors.
    let dec = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(&path)
        .args(["-f", "rawvideo", "-pix_fmt", "yuv422p10le", "pipe:1"])
        .output()
        .expect("ffmpeg failed to spawn");
    let _ = std::fs::remove_file(&path);
    assert!(
        dec.status.success(),
        "ffmpeg decode failed: {}",
        String::from_utf8_lossy(&dec.stderr)
    );
    assert!(
        dec.stderr.is_empty(),
        "ffmpeg reported decode errors/warnings: {}",
        String::from_utf8_lossy(&dec.stderr)
    );

    let expected_samples = expect_w * expect_h * 2; // Y (w*h) + U (w/2*h) + V (w/2*h)
    assert_eq!(dec.stdout.len(), expected_samples * 2);

    let samples: Vec<u16> = dec
        .stdout
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let y_len = expect_w * expect_h;
    let c_len = (expect_w / 2) * expect_h;
    (
        samples[..y_len].to_vec(),
        samples[y_len..y_len + c_len].to_vec(),
        samples[y_len + c_len..].to_vec(),
    )
}

#[test]
fn ljpeg_tiled_dng_applelog_prores_hq_decodes_cleanly_with_exact_18pct_gray_anchor() {
    // 18% neutral gray card in 14-bit Bayer with BlackLevel=64, WhiteLevel=16383:
    // linear 0.18 -> raw = round(64 + 0.18 * (16383 - 64)) = 3001.
    // Apple Log OETF(0.18) ≈ 0.488269 -> 10-bit limited Y = round(64 + 876 * 0.488269) = 492!
    let (w, h) = (320, 240);
    let gray_raw = (64.0f64 + 0.18 * (16383.0 - 64.0)).round() as u16;
    let bayer = vec![gray_raw; w * h];
    let dng = make_synthetic_ljpeg_dng(w, h, &bayer);

    let mut sess = StripFusedSession::new(PipelineConfig {
        out_w: 0,
        out_h: 0,
        prores_profile: ProresProfile::Hq,
        dng_quality: DngQuality::Balanced,
        dng_color: DngColorMode::Camera,
        dng_map: DngMap::AppleLog,
        lut: None,
        lut_intensity: 0.0,
        threads: 4,
        apply_lens_shading: true,
    })
    .unwrap();

    let (pkt, meta) = sess.encode_dng(&dng).expect("encode_dng LJpeg Apple Log");
    assert_eq!(meta.out_w, w as u32);
    assert_eq!(meta.out_h, h as u32);
    assert_eq!(&meta.fourcc, b"apch");
    assert_eq!(meta.color.primaries, 9);
    assert_eq!(meta.color.transfer, 2);
    assert_eq!(meta.color.matrix, 9);

    let mov = wrap_mov(&[pkt], meta.out_w, meta.out_h, &meta.fourcc);
    let (y, u, v) = decode_mov_with_ffmpeg(&mov, w, h);

    // Check every pixel matches expected Apple Log 18% gray Y=492, U=512, V=512 within ±2 LSB!
    let max_dy = y.iter().map(|&p| (p as i32 - 492).abs()).max().unwrap();
    let max_du = u.iter().map(|&p| (p as i32 - 512).abs()).max().unwrap();
    let max_dv = v.iter().map(|&p| (p as i32 - 512).abs()).max().unwrap();
    assert!(max_dy <= 2, "18% gray Apple Log Y drift: max_dy={max_dy}");
    assert!(max_du <= 2, "18% gray neutral U drift: max_du={max_du}");
    assert!(max_dv <= 2, "18% gray neutral V drift: max_dv={max_dv}");
}

#[test]
fn all_four_prores_profiles_and_non_mb_aligned_1080p_and_lut_decode_cleanly() {
    // 300x186 exercises non-multiple-of-16 width & height + partial slice decomposition (19 MBs = 8+8+2+1)!
    let (w, h) = (300, 186);
    let mut bayer = vec![0u16; w * h];
    for y in 0..h {
        for x in 0..w {
            // Smooth RGB gradient synthesized onto RGGB Bayer mosaic
            let r = (x as f32 / w as f32) * 0.8 + 0.1;
            let g = (y as f32 / h as f32) * 0.8 + 0.1;
            let b = (((x + y) as f32) / ((w + h) as f32)) * 0.7 + 0.15;
            let val = match ((y & 1) << 1) | (x & 1) {
                0 => r,
                1 | 2 => g,
                _ => b,
            };
            bayer[y * w + x] = (val * 65535.0) as u16;
        }
    }
    let dng = make_synthetic_uncompressed_dng(w, h, &bayer);

    let lut_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../sample-luts/golden_hour_17.cube");
    let lut = CubeLut3D::from_file_cached(lut_path.to_str().unwrap()).unwrap();

    for profile in [
        ProresProfile::Proxy,
        ProresProfile::Lt,
        ProresProfile::Standard,
        ProresProfile::Hq,
    ] {
        let mut sess = StripFusedSession::new(PipelineConfig {
            out_w: 0,
            out_h: 0,
            prores_profile: profile,
            dng_quality: DngQuality::Balanced,
            dng_color: DngColorMode::Camera,
            dng_map: DngMap::None,
            lut: Some(lut.clone()),
            lut_intensity: 0.65,
            threads: 4,
            apply_lens_shading: true,
        })
        .unwrap();
        let (pkt, meta) = sess.encode_dng(&dng).expect("encode profile");
        let mov = wrap_mov(&[pkt], meta.out_w, meta.out_h, &meta.fourcc);
        let (y, u, v) = decode_mov_with_ffmpeg(&mov, w, h);
        assert_eq!(y.len(), w * h);
        assert_eq!(u.len(), (w / 2) * h);
        assert_eq!(v.len(), (w / 2) * h);
    }

    // Also test downscaling + FAST half-size path!
    let mut sess_scale = StripFusedSession::new(PipelineConfig {
        out_w: 160,
        out_h: 98,
        prores_profile: ProresProfile::Hq,
        dng_quality: DngQuality::Fast,
        dng_color: DngColorMode::Auto,
        dng_map: DngMap::AppleLog,
        lut: None,
        lut_intensity: 0.0,
        threads: 4,
        apply_lens_shading: true,
    })
    .unwrap();
    let (pkt, meta) = sess_scale.encode_dng(&dng).expect("encode scaled");
    assert_eq!((meta.out_w, meta.out_h), (160, 98));
    let mov = wrap_mov(&[pkt], meta.out_w, meta.out_h, &meta.fourcc);
    let _ = decode_mov_with_ffmpeg(&mov, 160, 98);
}

#[test]
fn gradient_psnr_against_ideal_prores_hq_exceeds_50db() {
    let (w, h) = (256, 256);
    let mut bayer = vec![0u16; w * h];
    let mut ref_y = vec![0f64; w * h];
    for y in 0..h {
        for x in 0..w {
            // Smooth neutral ramp from 0.05 to 1.00 (hits WhiteLevel=65535 at corner, zero Bayer aliasing!)
            let v = 0.05
                + 0.95 * ((x as f64 / (w - 1) as f64) * 0.6 + (y as f64 / (h - 1) as f64) * 0.4);
            bayer[y * w + x] = (v * 65535.0).round() as u16;
            ref_y[y * w + x] = (64.0 + 876.0 * v).round();
        }
    }
    let dng = make_synthetic_uncompressed_dng(w, h, &bayer);
    let mut sess = StripFusedSession::new(PipelineConfig {
        out_w: 0,
        out_h: 0,
        prores_profile: ProresProfile::Hq,
        dng_quality: DngQuality::Balanced,
        dng_color: DngColorMode::D65,
        dng_map: DngMap::None,
        lut: None,
        lut_intensity: 0.0,
        threads: 4,
        apply_lens_shading: true,
    })
    .unwrap();
    let (pkt, meta) = sess.encode_dng(&dng).unwrap();
    let mov = wrap_mov(&[pkt], meta.out_w, meta.out_h, &meta.fourcc);
    let (dec_y, dec_u, dec_v) = decode_mov_with_ffmpeg(&mov, w, h);

    // Exclude 2-pixel border mirror edge when computing PSNR.
    let mut mse = 0.0f64;
    let mut n = 0usize;
    for y in 2..h - 2 {
        for x in 2..w - 2 {
            let d = dec_y[y * w + x] as f64 - ref_y[y * w + x];
            mse += d * d;
            n += 1;
        }
    }
    mse /= n as f64;
    let psnr = 10.0 * ((1023.0 * 1023.0) / mse.max(1e-9)).log10();
    eprintln!("[parity] Smooth 256x256 DNG -> ProRes 422 HQ PSNR = {psnr:.2} dB");
    assert!(psnr >= 50.0, "PSNR too low: {psnr:.2} dB");

    let max_chroma_err = dec_u
        .iter()
        .chain(dec_v.iter())
        .map(|&c| (c as i32 - 512).abs())
        .max()
        .unwrap();
    assert!(max_chroma_err <= 2, "Neutral chroma err = {max_chroma_err}");
}

#[test]
fn blown_out_window_10bit_dng_decodes_neutral_white_in_ffmpeg() {
    let (w, h) = (128usize, 96usize);
    let bl = 64u16;
    let wl = 1023u16;
    let raw_hi = 812u16; // 78% sensor ceiling -> triggers LibRaw adjust_maximum(0.75)
    let asn = [0.5f64, 1.0, 0.7];
    let mut pixels = vec![0u16; w * h];
    for y in 0..h {
        for x in 0..w {
            let ch = [0, 1, 1, 2][((y & 1) << 1) | (x & 1)];
            let v = if y < h / 2 {
                (bl as f64 + 250.0 * asn[ch]).round() as u16
            } else {
                raw_hi
            };
            pixels[y * w + x] = v.min(wl);
        }
    }
    let mut packed = Vec::with_capacity(w * h * 10 / 8);
    for row in pixels.chunks_exact(w) {
        for g in row.chunks_exact(4) {
            packed.push((g[0] >> 2) as u8);
            packed.push((((g[0] & 3) << 6) | (g[1] >> 4)) as u8);
            packed.push((((g[1] & 0xF) << 4) | (g[2] >> 6)) as u8);
            packed.push((((g[2] & 0x3F) << 2) | (g[3] >> 8)) as u8);
            packed.push((g[3] & 0xFF) as u8);
        }
    }
    let cm1_bytes: Vec<u8> = [7675i32, -2195, -305, -5860, 14118, 1857, -2425, 4007, 6578]
        .iter()
        .flat_map(|&n| [n.to_le_bytes(), 10000i32.to_le_bytes()].concat())
        .collect();
    let make_entries = |base: u32| -> Vec<TiffEntrySpec> {
        vec![
            tag_u32(254, &[0]),
            tag_u32(256, &[w as u32]),
            tag_u32(257, &[h as u32]),
            tag_u16(258, &[10]),
            tag_u16(259, &[1]),
            tag_u16(262, &[32803]),
            tag_u32(273, &[base]),
            tag_u16(277, &[1]),
            tag_u32(278, &[h as u32]),
            tag_u32(279, &[packed.len() as u32]),
            tag_u16(33421, &[2, 2]),
            tag_bytes(33422, &[0, 1, 1, 2]),
            tag_u32(50714, &[bl as u32]),
            tag_u32(50717, &[wl as u32]),
            TiffEntrySpec {
                tag: 50721,
                typ: 10,
                count: 9,
                bytes: cm1_bytes.clone(),
            },
            tag_rationals(
                50728,
                &[(50_000, 100_000), (100_000, 100_000), (70_000, 100_000)],
            ),
            tag_u16(50778, &[21]),
        ]
    };
    let (_, payload_off) = build_dng(make_entries(0), &[]);
    let (dng, actual_off) = build_dng(make_entries(payload_off as u32), &packed);
    assert_eq!(payload_off, actual_off);

    let mut sess = StripFusedSession::new(PipelineConfig {
        out_w: 0,
        out_h: 0,
        prores_profile: ProresProfile::Hq,
        dng_quality: DngQuality::Balanced,
        dng_color: DngColorMode::Camera,
        dng_map: DngMap::AppleLog,
        lut: None,
        lut_intensity: 0.0,
        threads: 4,
        apply_lens_shading: true,
    })
    .unwrap();
    let (pkt, meta) = sess.encode_dng(&dng).expect("encode 10-bit highlight DNG");
    let mov = wrap_mov(&[pkt], meta.out_w, meta.out_h, &meta.fourcc);
    let (dec_y, dec_u, dec_v) = decode_mov_with_ffmpeg(&mov, w, h);

    // Highlight region center (y = 72, x = 64): must be pure neutral Apple Log white (Y~672, U=512, V=512)!
    let hy = dec_y[72 * w + 64] as i32;
    let hu = dec_u[72 * (w / 2) + 32] as i32;
    let hv = dec_v[72 * (w / 2) + 32] as i32;
    assert!(
        (hy - 672).abs() <= 4 && (hu - 512).abs() <= 2 && (hv - 512).abs() <= 2,
        "Blown highlight not neutral white! Y={hy} U={hu} V={hv}"
    );

    // Midtone gray center (y = 24, x = 64): must match LibRaw adjust_maximum exposure (250/748 -> Y~557, U=512, V=512)!
    let my = dec_y[24 * w + 64] as i32;
    let mu = dec_u[24 * (w / 2) + 32] as i32;
    let mv = dec_v[24 * (w / 2) + 32] as i32;
    assert!(
        (my - 557).abs() <= 4 && (mu - 512).abs() <= 2 && (mv - 512).abs() <= 2,
        "Midtone exposure/neutrality mismatch! Y={my} U={mu} V={mv}"
    );
}

#[test]
fn unsupported_dng_returns_unsupported() {
    // Non-RAW standard RGB TIFF (Photometric=2) -> must return Unsupported!
    let (dng, _) = build_dng(
        vec![
            tag_u32(256, &[64]),
            tag_u32(257, &[64]),
            tag_u16(258, &[16]),
            tag_u16(259, &[1]),
            tag_u16(262, &[2]), // Photometric = RGB (non-RAW)
        ],
        &[],
    );
    let sess = StripFusedSession::new(PipelineConfig {
        out_w: 0,
        out_h: 0,
        prores_profile: ProresProfile::Hq,
        dng_quality: DngQuality::Balanced,
        dng_color: DngColorMode::Camera,
        dng_map: DngMap::None,
        lut: None,
        lut_intensity: 0.0,
        threads: 2,
        apply_lens_shading: true,
    })
    .unwrap();
    let err = sess.probe(&dng).unwrap_err();
    assert!(
        matches!(err, EngineError::Unsupported(_)),
        "expected Unsupported, got {err:?}"
    );
}

#[test]
fn ffi_roundtrip_and_4k_benchmark() {
    use prf_dng_engine::ffi::*;
    use std::ptr;

    let (w, h) = (4096, 3072);
    let mut bayer = vec![0u16; w * h];
    for y in 0..h {
        let row_base = ((y * 13) & 0x3FFF) as u16;
        for x in 0..w {
            bayer[y * w + x] = (row_base.wrapping_add(((x * 7) & 0x3FFF) as u16) % 16000) + 64;
        }
    }
    let dng = make_synthetic_ljpeg_dng(w, h, &bayer);
    eprintln!(
        "[bench] 4K (4096x3072) tiled LJpeg DNG size = {:.2} MiB",
        dng.len() as f64 / (1024.0 * 1024.0)
    );

    let cfg = PrfRsConfig {
        out_w: 0,
        out_h: 0,
        prores_profile: 3, // HQ
        dng_quality: 1,    // BALANCED
        dng_color: 0,      // CAMERA
        dng_map: 1,        // APPLE_LOG
        lut_path: ptr::null(),
        lut_intensity: 0.0,
        threads: 0, // auto all cores
        disable_lens_shading: 0,
    };

    let mut err_buf = [0 as std::os::raw::c_char; 256];
    let sess = unsafe { prf_rs_session_create(&cfg, err_buf.as_mut_ptr(), err_buf.len()) };
    assert!(!sess.is_null());

    let mut meta = PrfRsFrameMeta {
        raw_w: 0,
        raw_h: 0,
        out_w: 0,
        out_h: 0,
        fourcc: [0; 4],
        color_primaries: 0,
        color_trc: 0,
        color_space: 0,
    };
    let rc_probe = unsafe {
        prf_rs_probe_dng(
            sess,
            dng.as_ptr(),
            dng.len(),
            &mut meta,
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    assert_eq!(rc_probe, 0);
    assert_eq!((meta.out_w, meta.out_h), (4096, 3072));

    // Warmup 1 frame (allocates reusable 24 MiB Bayer buffer + output buffer)
    let mut out_ptr: *const u8 = ptr::null();
    let mut out_len: usize = 0;
    let rc0 = unsafe {
        prf_rs_encode_dng(
            sess,
            dng.as_ptr(),
            dng.len(),
            &mut out_ptr,
            &mut out_len,
            &mut meta,
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    assert_eq!(rc0, 0);
    assert!(out_len > 100_000);

    // Verify 4K encoded frame decodes cleanly in real ffmpeg!
    let pkt_slice = unsafe { std::slice::from_raw_parts(out_ptr, out_len) };
    let mov = wrap_mov(&[pkt_slice], meta.out_w, meta.out_h, &meta.fourcc);
    let _ = decode_mov_with_ffmpeg(&mov, w, h);

    // Time 4 steady-state 4K frames!
    let frames = 4;
    let t0 = std::time::Instant::now();
    for _ in 0..frames {
        let rc = unsafe {
            prf_rs_encode_dng(
                sess,
                dng.as_ptr(),
                dng.len(),
                &mut out_ptr,
                &mut out_len,
                &mut meta,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        assert_eq!(rc, 0);
    }
    let dt = t0.elapsed();
    let ms_per_frame = dt.as_secs_f64() * 1000.0 / frames as f64;
    eprintln!(
        "[bench] Rust Strip-Fused 4K (4096x3072) LJpeg DNG -> Apple Log ProRes 422 HQ: \
         {ms_per_frame:.1} ms/frame ({:.2} fps), pkt={:.2} MiB",
        1000.0 / ms_per_frame,
        out_len as f64 / (1024.0 * 1024.0)
    );

    unsafe { prf_rs_session_destroy(sess) };
}

#[test]
fn high_entropy_4k_textured_dng_decodes_cleanly_and_handles_slice_budget() {
    // High-contrast, fine-detail textured 4K frame (edges + pseudo-random sensor grain)
    // exercises realistic ProRes HQ bitrates (~3-5 MiB/frame) and the >65535B slice guard.
    let (w, h) = (4096, 3072);
    let mut bayer = vec![0u16; w * h];
    for y in 0..h {
        let mut s = (y as u32).wrapping_mul(0x9E37_79B9) ^ 0xA5A5_1234;
        for x in 0..w {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            let checker = if ((x >> 2) ^ (y >> 2)) & 1 == 0 {
                11000u32
            } else {
                2200u32
            };
            let grain = s & 0x0FFF;
            bayer[y * w + x] = (64 + checker + grain).min(16383) as u16;
        }
    }
    let dng = make_synthetic_ljpeg_dng(w, h, &bayer);

    let mut sess = StripFusedSession::new(PipelineConfig {
        out_w: 0,
        out_h: 0,
        prores_profile: ProresProfile::Hq,
        dng_quality: DngQuality::Balanced,
        dng_color: DngColorMode::Camera,
        dng_map: DngMap::AppleLog,
        lut: None,
        lut_intensity: 0.0,
        threads: 0,
        apply_lens_shading: true,
    })
    .unwrap();

    // Warmup
    let (pkt0, meta) = sess.encode_dng(&dng).expect("encode textured 4K");
    assert_eq!((meta.out_w, meta.out_h), (4096, 3072));
    assert!(
        pkt0.len() > 1_000_000 && pkt0.len() < 9_000_000,
        "expected 1..9 MiB textured ProRes HQ frame within SMPTE envelope, got {}",
        pkt0.len()
    );
    let mov = wrap_mov(&[pkt0], meta.out_w, meta.out_h, &meta.fourcc);
    let _ = decode_mov_with_ffmpeg(&mov, w, h);

    let frames = 3;
    let t0 = std::time::Instant::now();
    let mut last_len = 0usize;
    for _ in 0..frames {
        let (pkt, _) = sess.encode_dng(&dng).unwrap();
        last_len = pkt.len();
    }
    let ms_per_frame = t0.elapsed().as_secs_f64() * 1000.0 / frames as f64;
    eprintln!(
        "[bench] Rust Strip-Fused 4K high-entropy textured LJpeg DNG -> Apple Log ProRes 422 HQ: \
         {ms_per_frame:.1} ms/frame ({:.2} fps), dng={:.2} MiB, pkt={:.2} MiB",
        1000.0 / ms_per_frame,
        dng.len() as f64 / (1024.0 * 1024.0),
        last_len as f64 / (1024.0 * 1024.0),
    );
}

#[test]
fn ffi_decode_dng_yuv_all_four_formats_and_non_mb_aligned_dims() {
    use prf_dng_engine::ffi::{
        prf_rs_decode_dng_yuv, prf_rs_session_create, prf_rs_session_destroy, PrfRsConfig,
        PrfRsFrameMeta,
    };

    // 132x98 non-MB-aligned DNG filled with 18% linear gray -> Apple Log anchor:
    // 10-bit limited Y = 64 + 876 * (31999/65535) = 491.7; 8-bit limited Y = 123; neutral U/V = 512 / 128!
    let (w, h) = (132usize, 98usize);
    let gray18 = (64.0f64 + 0.18 * (16383.0 - 64.0)).round() as u16;
    let mut bayer = vec![gray18; w * h];
    // Put corner at 16383 so adjust_maximum does not alter the 18% gray anchor.
    bayer[0] = 16383;
    let dng = make_synthetic_ljpeg_dng(w, h, &bayer);

    let cfg = PrfRsConfig {
        out_w: 0,
        out_h: 0,
        prores_profile: 3,
        dng_quality: 1,
        dng_color: 0,
        dng_map: 1, // Apple Log
        lut_path: std::ptr::null(),
        lut_intensity: 0.0,
        threads: 4,
        disable_lens_shading: 0,
    };
    let mut err = [0 as std::os::raw::c_char; 256];
    let sess = unsafe { prf_rs_session_create(&cfg, err.as_mut_ptr(), err.len()) };
    assert!(!sess.is_null(), "session create failed");

    // 1) YUV420P (with padded strides simulating 32-byte aligned AVFrame linesizes)
    let (sy, su, sv) = (160usize, 96usize, 96usize);
    let (mut y8, mut u8p, mut v8p) = (
        vec![0u8; h * sy],
        vec![0u8; (h / 2) * su],
        vec![0u8; (h / 2) * sv],
    );
    let mut meta = PrfRsFrameMeta {
        raw_w: 0,
        raw_h: 0,
        out_w: 0,
        out_h: 0,
        fourcc: [0; 4],
        color_primaries: 0,
        color_trc: 0,
        color_space: 0,
    };
    let rc = unsafe {
        prf_rs_decode_dng_yuv(
            sess,
            dng.as_ptr(),
            dng.len(),
            0, // YUV420P
            y8.as_mut_ptr(),
            sy,
            u8p.as_mut_ptr(),
            su,
            v8p.as_mut_ptr(),
            sv,
            &mut meta,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(rc, 0, "YUV420P decode failed");
    assert_eq!((meta.out_w as usize, meta.out_h as usize), (w, h));
    let cy = y8[48 * sy + 64] as i32;
    let cu = u8p[24 * su + 32] as i32;
    let cv = v8p[24 * sv + 32] as i32;
    assert!(
        (cy - 123).abs() <= 1 && (cu - 128).abs() <= 1 && (cv - 128).abs() <= 1,
        "YUV420P 18% Apple Log anchor mismatch: Y={cy} U={cu} V={cv}"
    );

    // 2) NV12 (dst_v = NULL, interleaved UV)
    let mut nv_y = vec![0u8; h * sy];
    let mut nv_uv = vec![0u8; (h / 2) * sy];
    let rc_nv = unsafe {
        prf_rs_decode_dng_yuv(
            sess,
            dng.as_ptr(),
            dng.len(),
            1, // NV12
            nv_y.as_mut_ptr(),
            sy,
            nv_uv.as_mut_ptr(),
            sy,
            std::ptr::null_mut(),
            0,
            &mut meta,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(rc_nv, 0, "NV12 decode failed");
    assert_eq!(nv_y[48 * sy + 64], y8[48 * sy + 64]);
    assert_eq!(nv_uv[24 * sy + 64], u8p[24 * su + 32]);
    assert_eq!(nv_uv[24 * sy + 65], v8p[24 * sv + 32]);

    // 3) YUV420P10LE & 4) YUV422P10LE
    let (sy10, sc10) = (288usize, 160usize);
    for (fmt_code, ch) in [(2i32, h / 2), (3i32, h)] {
        let mut y10 = vec![0u8; h * sy10];
        let mut u10 = vec![0u8; ch * sc10];
        let mut v10 = vec![0u8; ch * sc10];
        let r = unsafe {
            prf_rs_decode_dng_yuv(
                sess,
                dng.as_ptr(),
                dng.len(),
                fmt_code,
                y10.as_mut_ptr(),
                sy10,
                u10.as_mut_ptr(),
                sc10,
                v10.as_mut_ptr(),
                sc10,
                &mut meta,
                err.as_mut_ptr(),
                err.len(),
            )
        };
        assert_eq!(r, 0, "10-bit fmt={fmt_code} decode failed");
        let py = u16::from_le_bytes([y10[48 * sy10 + 64 * 2], y10[48 * sy10 + 64 * 2 + 1]]) as i32;
        let cy_row = if fmt_code == 2 { 24 } else { 48 };
        let pu = u16::from_le_bytes([u10[cy_row * sc10 + 32 * 2], u10[cy_row * sc10 + 32 * 2 + 1]])
            as i32;
        let pv = u16::from_le_bytes([v10[cy_row * sc10 + 32 * 2], v10[cy_row * sc10 + 32 * 2 + 1]])
            as i32;
        assert!(
            (py - 492).abs() <= 2 && (pu - 512).abs() <= 2 && (pv - 512).abs() <= 2,
            "10-bit fmt={fmt_code} anchor mismatch: Y={py} U={pu} V={pv}"
        );
    }

    unsafe { prf_rs_session_destroy(sess) };
}

#[test]
fn prores_4444_ap4h_dng_and_direct_yuv_roundtrip_preserve_444_chroma_in_ffmpeg() {
    use prf_dng_engine::ffi::{
        prf_rs_encode_yuv_prores, prf_rs_session_create, prf_rs_session_destroy, PrfRsConfig,
        PrfRsFrameMeta,
    };

    // 1. DNG -> ProRes 4444 (ap4h) with Apple Log + .cube LUT + non-MB-aligned height (192x108)!
    let (w, h) = (192usize, 108usize);
    let mut bayer = vec![0u16; w * h];
    for y in 0..h {
        for x in 0..w {
            let v = (((x * 13 + y * 7) % 1000) as f32 / 1000.0) * 0.7 + 0.1;
            bayer[y * w + x] = (v * 65535.0) as u16;
        }
    }
    let dng = make_synthetic_uncompressed_dng(w, h, &bayer);
    let lut_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../sample-luts/golden_hour_17.cube");
    let lut = CubeLut3D::from_file_cached(lut_path.to_str().unwrap()).unwrap();

    let mut sess = StripFusedSession::new(PipelineConfig {
        out_w: 0,
        out_h: 0,
        prores_profile: ProresProfile::Prores4444,
        dng_quality: DngQuality::Balanced,
        dng_color: DngColorMode::Camera,
        dng_map: DngMap::AppleLog,
        lut: Some(lut),
        lut_intensity: 0.75,
        threads: 4,
        apply_lens_shading: true,
    })
    .unwrap();
    let (pkt, meta) = sess.encode_dng(&dng).expect("encode ProRes 4444");
    assert_eq!(&meta.fourcc, b"ap4h");
    let mov = wrap_mov(&[pkt], meta.out_w, meta.out_h, &meta.fourcc);
    let mov_path = std::env::temp_dir().join(format!("prf_4444_dng_{}.mov", std::process::id()));
    std::fs::write(&mov_path, &mov).unwrap();

    // Verify ffprobe recognizes FourCC ap4h, profile 4444, native 4:4:4 pix_fmt yuv444p12le,
    // and bitstream BT.2020nc color tags inside the decoded frame!
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name,codec_tag_string,profile,pix_fmt,width,height:frame=color_space,color_primaries",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(&mov_path)
        .output()
        .expect("ffprobe failed");
    assert!(probe.status.success());
    let probe_txt = String::from_utf8_lossy(&probe.stdout);
    assert!(probe_txt.contains("codec_name=prores"), "{probe_txt}");
    assert!(probe_txt.contains("codec_tag_string=ap4h"), "{probe_txt}");
    assert!(probe_txt.contains("profile=4444"), "{probe_txt}");
    assert!(probe_txt.contains("pix_fmt=yuv444p12le"), "{probe_txt}");
    assert!(probe_txt.contains("color_space=bt2020nc"), "{probe_txt}");
    assert!(probe_txt.contains("color_primaries=bt2020"), "{probe_txt}");
    let _ = std::fs::remove_file(&mov_path);

    // 2. Direct YUV444P10LE -> prf_rs_encode_yuv_prores -> FFmpeg decode with 1-px chroma detail!
    let (w2, h2) = (128usize, 80usize);
    let stride = w2 * 2 + 16;
    let mut y_in = vec![0u8; h2 * stride];
    let mut u_in = vec![0u8; h2 * stride];
    let mut v_in = vec![0u8; h2 * stride];
    let mut y_ref = vec![0u16; w2 * h2];
    let mut u_ref = vec![0u16; w2 * h2];
    let mut v_ref = vec![0u16; w2 * h2];
    for r in 0..h2 {
        for x in 0..w2 {
            let yv = (120 + (x * 5 + r * 3) % 700) as u16;
            // Sharp 2-pixel alternating color stripes (tests true 4:4:4 chroma retention)
            let uv = if ((x / 2) & 1) == 0 { 260u16 } else { 764u16 };
            let vv = if ((x / 2) & 1) == 0 { 740u16 } else { 284u16 };
            y_ref[r * w2 + x] = yv;
            u_ref[r * w2 + x] = uv;
            v_ref[r * w2 + x] = vv;
            y_in[r * stride + x * 2..r * stride + x * 2 + 2].copy_from_slice(&yv.to_le_bytes());
            u_in[r * stride + x * 2..r * stride + x * 2 + 2].copy_from_slice(&uv.to_le_bytes());
            v_in[r * stride + x * 2..r * stride + x * 2 + 2].copy_from_slice(&vv.to_le_bytes());
        }
    }

    let mut err = [0 as std::os::raw::c_char; 256];
    let cfg = PrfRsConfig {
        out_w: w2 as u32,
        out_h: h2 as u32,
        prores_profile: 4, // PRF_RS_PRORES_4444
        dng_quality: 1,
        dng_color: 0,
        dng_map: 0,
        lut_path: std::ptr::null(),
        lut_intensity: 0.0,
        threads: 2,
        disable_lens_shading: 0,
    };
    let rs_sess = unsafe { prf_rs_session_create(&cfg, err.as_mut_ptr(), err.len()) };
    assert!(!rs_sess.is_null(), "4444 session create failed");

    let mut out_ptr: *const u8 = std::ptr::null();
    let mut out_len: usize = 0;
    let mut fmeta = unsafe { std::mem::zeroed::<PrfRsFrameMeta>() };
    let rc = unsafe {
        prf_rs_encode_yuv_prores(
            rs_sess,
            4, // PRF_RS_PIXFMT_YUV444P10LE
            w2 as u32,
            h2 as u32,
            1,
            1,
            1,
            y_in.as_ptr(),
            stride,
            u_in.as_ptr(),
            stride,
            v_in.as_ptr(),
            stride,
            &mut out_ptr,
            &mut out_len,
            &mut fmeta,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(rc, 0, "prf_rs_encode_yuv_prores 4444 failed");
    assert_eq!(&fmeta.fourcc, b"ap4h");
    let pkt444 = unsafe { std::slice::from_raw_parts(out_ptr, out_len) };
    let mov444 = wrap_mov(&[pkt444], w2 as u32, h2 as u32, b"ap4h");
    unsafe { prf_rs_session_destroy(rs_sess) };

    let m2_path = std::env::temp_dir().join(format!("prf_4444_yuv_{}.mov", std::process::id()));
    std::fs::write(&m2_path, &mov444).unwrap();
    let dec = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-i",
            m2_path.to_str().unwrap(),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "yuv444p10le",
            "-",
        ])
        .output()
        .expect("ffmpeg decode 4444");
    let _ = std::fs::remove_file(&m2_path);
    assert!(dec.status.success());
    let expected_bytes = w2 * h2 * 2 * 3;
    assert_eq!(dec.stdout.len(), expected_bytes);

    let plane_samples = |offset: usize| -> Vec<u16> {
        dec.stdout[offset..offset + w2 * h2 * 2]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect()
    };
    let y_dec = plane_samples(0);
    let u_dec = plane_samples(w2 * h2 * 2);
    let v_dec = plane_samples(w2 * h2 * 4);
    let psnr10 = |a: &[u16], b: &[u16]| -> f64 {
        let mse = a
            .iter()
            .zip(b.iter())
            .map(|(&x, &y)| {
                let d = x as f64 - y as f64;
                d * d
            })
            .sum::<f64>()
            / (a.len() as f64);
        if mse < 1e-12 {
            99.0
        } else {
            10.0 * (1023.0 * 1023.0 / mse).log10()
        }
    };
    let py = psnr10(&y_ref, &y_dec);
    let pu = psnr10(&u_ref, &u_dec);
    let pv = psnr10(&v_ref, &v_dec);
    assert!(
        py > 48.0 && pu > 45.0 && pv > 45.0,
        "ProRes 4444 PSNR too low: Y={py:.2} U={pu:.2} V={pv:.2}"
    );
}

#[test]
fn ffi_video_lut_apply_yuv_matches_ffmpeg_lut3d_within_high_psnr() {
    use prf_dng_engine::ffi::{prf_rs_lut_apply_yuv, prf_rs_lut_create, prf_rs_lut_destroy};
    use std::ffi::CString;

    let lut_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../sample-luts/golden_hour_17.cube");
    let lut_c = CString::new(lut_path.to_str().unwrap()).unwrap();
    let mut err = [0 as std::os::raw::c_char; 256];
    let h_lut = unsafe { prf_rs_lut_create(lut_c.as_ptr(), 1.0, 2, err.as_mut_ptr(), err.len()) };
    assert!(!h_lut.is_null(), "prf_rs_lut_create failed");

    let (w, h) = (128usize, 80usize);
    let sy = w * 2;
    let sc = w;
    let mut y_in = vec![0u8; h * sy];
    let mut u_in = vec![0u8; h * sc];
    let mut v_in = vec![0u8; h * sc];
    for r in 0..h {
        for x in 0..w {
            let yv = (128 + ((x * 5 + r * 4) % 700)) as u16;
            y_in[r * sy + x * 2..r * sy + x * 2 + 2].copy_from_slice(&yv.to_le_bytes());
        }
        for cx in 0..(w / 2) {
            let uv = (320 + ((cx * 6 + r * 3) % 380)) as u16;
            let vv = (340 + ((cx * 5 + r * 4) % 360)) as u16;
            u_in[r * sc + cx * 2..r * sc + cx * 2 + 2].copy_from_slice(&uv.to_le_bytes());
            v_in[r * sc + cx * 2..r * sc + cx * 2 + 2].copy_from_slice(&vv.to_le_bytes());
        }
    }

    // Reference: FFmpeg lut3d on identical YUV422P10LE BT.709 frame
    let raw_in_path = std::env::temp_dir().join(format!("prf_vlut_in_{}.yuv", std::process::id()));
    {
        let mut f = std::fs::File::create(&raw_in_path).unwrap();
        f.write_all(&y_in).unwrap();
        f.write_all(&u_in).unwrap();
        f.write_all(&v_in).unwrap();
    }
    let vf = format!(
        "scale=in_color_matrix=bt709:out_color_matrix=bt709,format=gbrp16le,lut3d=file={}:interp=tetrahedral,scale=in_color_matrix=bt709:out_color_matrix=bt709,format=yuv422p10le",
        lut_path.to_str().unwrap()
    );
    let ff = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "yuv422p10le",
            "-s",
            &format!("{w}x{h}"),
            "-i",
            raw_in_path.to_str().unwrap(),
            "-vf",
            &vf,
            "-f",
            "rawvideo",
            "-pix_fmt",
            "yuv422p10le",
            "-",
        ])
        .output()
        .expect("ffmpeg lut3d ref");
    let _ = std::fs::remove_file(&raw_in_path);
    assert!(
        ff.status.success(),
        "{}",
        String::from_utf8_lossy(&ff.stderr)
    );
    let ref_y: Vec<u16> = ff.stdout[..w * h * 2]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();

    // Rust in-place NEON YUV LUT on the same buffer
    let rc = unsafe {
        prf_rs_lut_apply_yuv(
            h_lut,
            3, // YUV422P10LE
            w as u32,
            h as u32,
            0, // BT709
            0, // limited
            y_in.as_mut_ptr(),
            sy,
            u_in.as_mut_ptr(),
            sc,
            v_in.as_mut_ptr(),
            sc,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(rc, 0, "prf_rs_lut_apply_yuv failed");
    unsafe { prf_rs_lut_destroy(h_lut) };

    let got_y: Vec<u16> = y_in
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let mse = ref_y
        .iter()
        .zip(got_y.iter())
        .map(|(&a, &b)| {
            let d = a as f64 - b as f64;
            d * d
        })
        .sum::<f64>()
        / (ref_y.len() as f64);
    let psnr = if mse < 1e-12 {
        99.0
    } else {
        10.0 * (1023.0 * 1023.0 / mse).log10()
    };
    assert!(
        psnr > 48.0,
        "Rust video LUT vs FFmpeg lut3d PSNR too low: {psnr:.2} dB"
    );
}

#[test]
fn linear_raw_3ch_dng_decodes_cleanly_in_real_ffmpeg_prores_hq_and_4444() {
    let (w, h) = (128usize, 96usize);
    let bl = 64u16;
    let wl = 65535u16;
    // Neutral 18% gray patch (top half) + bright neutral white patch (bottom half)
    let mut raw16 = Vec::with_capacity(w * h * 3 * 2);
    for y in 0..h {
        let val: u16 = if y < h / 2 {
            (bl as f64 + 0.18 * (wl - bl) as f64).round() as u16
        } else {
            wl
        };
        for _ in 0..w {
            raw16.extend_from_slice(&val.to_le_bytes());
            raw16.extend_from_slice(&val.to_le_bytes());
            raw16.extend_from_slice(&val.to_le_bytes());
        }
    }
    let cm1_bytes: Vec<u8> = [
        32406i32, -15372, -4986, -9689, 18758, 415, 557, -2040, 10570,
    ]
    .iter()
    .flat_map(|&n| [n.to_le_bytes(), 10000i32.to_le_bytes()].concat())
    .collect();
    let make_entries = |base: u32| -> Vec<TiffEntrySpec> {
        vec![
            tag_u32(254, &[0]),
            tag_u32(256, &[w as u32]),
            tag_u32(257, &[h as u32]),
            tag_u16(258, &[16, 16, 16]),
            tag_u16(259, &[1]),
            tag_u16(262, &[34892]), // Photometric = LinearRaw
            tag_u32(273, &[base]),
            tag_u16(277, &[3]), // SamplesPerPixel = 3
            tag_u32(278, &[h as u32]),
            tag_u32(279, &[raw16.len() as u32]),
            tag_u32(50714, &[bl as u32, bl as u32, bl as u32]),
            tag_u32(50717, &[wl as u32]),
            TiffEntrySpec {
                tag: 50721,
                typ: 10,
                count: 9,
                bytes: cm1_bytes.clone(),
            },
            tag_rationals(50728, &[(1000, 1000), (1000, 1000), (1000, 1000)]),
            tag_u16(50778, &[21]),
        ]
    };
    let (_, payload_off) = build_dng(make_entries(0), &[]);
    let (dng, actual_off) = build_dng(make_entries(payload_off as u32), &raw16);
    assert_eq!(payload_off, actual_off);

    for &prof in &[ProresProfile::Hq, ProresProfile::Prores4444] {
        let mut sess = StripFusedSession::new(PipelineConfig {
            out_w: 0,
            out_h: 0,
            prores_profile: prof,
            dng_quality: DngQuality::Balanced,
            dng_color: DngColorMode::Camera,
            dng_map: DngMap::AppleLog,
            lut: None,
            lut_intensity: 0.0,
            threads: 2,
            apply_lens_shading: false,
        })
        .unwrap();
        let (pkt, meta) = sess.encode_dng(&dng).expect("encode LinearRaw ProRes");
        let mov = wrap_mov(&[pkt], meta.out_w, meta.out_h, &meta.fourcc);
        let (dec_y, dec_u, dec_v, cw) = if prof.is_444() {
            let p = std::env::temp_dir().join(format!("prf_linraw444_{}.mov", std::process::id()));
            std::fs::write(&p, &mov).unwrap();
            let probe = Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "stream=codec_name,width,height,pix_fmt",
                    "-of",
                    "default=nw=1:nk=1",
                    p.to_str().unwrap(),
                ])
                .output()
                .expect("ffprobe");
            assert!(probe.status.success());
            let lines: Vec<String> = String::from_utf8_lossy(&probe.stdout)
                .lines()
                .map(|s| s.trim().to_owned())
                .collect();
            assert_eq!(lines, vec!["prores", "128", "96", "yuv444p12le"]);
            let dec = Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-i",
                    p.to_str().unwrap(),
                    "-f",
                    "rawvideo",
                    "-pix_fmt",
                    "yuv444p10le",
                    "-",
                ])
                .output()
                .expect("ffmpeg decode 4444");
            let _ = std::fs::remove_file(&p);
            assert!(dec.status.success());
            let plane = |off: usize| -> Vec<u16> {
                dec.stdout[off..off + w * h * 2]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect()
            };
            (plane(0), plane(w * h * 2), plane(w * h * 4), w)
        } else {
            let (dy, du, dv) = decode_mov_with_ffmpeg(&mov, w, h);
            (dy, du, dv, w / 2)
        };

        let cx = if prof.is_444() { 64 } else { 32 };
        // Top half = 18% gray in Apple Log -> P = 0.488269 -> Y10 = 64 + 876*0.488269 = 492, U=512, V=512
        let my = dec_y[24 * w + 64] as i32;
        let mu = dec_u[24 * cw + cx] as i32;
        let mv = dec_v[24 * cw + cx] as i32;
        assert!(
            (my - 492).abs() <= 4 && (mu - 512).abs() <= 2 && (mv - 512).abs() <= 2,
            "LinearRaw {prof:?} 18% gray Apple Log mismatch: Y={my} U={mu} V={mv}"
        );
        // Bottom half = 1.0 white in Apple Log -> P = 0.694553 -> Y10 = 64 + 876*0.694553 = 672, U=512, V=512
        let hy = dec_y[72 * w + 64] as i32;
        let hu = dec_u[72 * cw + cx] as i32;
        let hv = dec_v[72 * cw + cx] as i32;
        assert!(
            (hy - 672).abs() <= 4 && (hu - 512).abs() <= 2 && (hv - 512).abs() <= 2,
            "LinearRaw {prof:?} white Apple Log mismatch: Y={hy} U={hu} V={hv}"
        );
    }
}
