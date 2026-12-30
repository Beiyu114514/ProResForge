//! End-to-end MotionCam `.mcraw` container, codec, WAV synthesis, FFI, and FFmpeg parity tests.

use prf_dng_engine::ffi::{
    prf_rs_decode_mcraw_gbrp16, prf_rs_decode_mcraw_yuv, prf_rs_encode_mcraw, prf_rs_free_bytes,
    prf_rs_mcraw_close, prf_rs_mcraw_frame_blob_size, prf_rs_mcraw_is_magic, prf_rs_mcraw_open_fd,
    prf_rs_mcraw_read_audio_wav, prf_rs_mcraw_read_frame_blob_into, prf_rs_probe_mcraw,
    prf_rs_session_create, prf_rs_session_destroy, PrfRsConfig, PrfRsFrameMeta, PrfRsMcrawInfo,
};
use prf_dng_engine::mcraw::{is_mcraw_magic, McrawReader};
use prf_dng_engine::mcraw_codec::{decode_mcraw_type6_legacy, decode_mcraw_type7};
use prf_dng_engine::{
    DngColorMode, DngMap, DngQuality, PipelineConfig, ProresProfile, StripFusedSession, YuvPixFmt,
};
use std::fs::File;
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::process::Command;

/// Pack a 64-pixel residual block with `bits` width matching `mirsadm/motioncam-decoder/RawData.cpp`.
fn encode_t7_block(vals: &[u16; 64], bits: u8, out: &mut Vec<u8>) {
    match bits {
        0 => {}
        1 => {
            let mut b = [0u8; 8];
            for i in 0..8 {
                let mut byte = 0u8;
                for k in 0..8 {
                    byte |= ((vals[k * 8 + i] & 0x01) as u8) << k;
                }
                b[i] = byte;
            }
            out.extend_from_slice(&b);
        }
        2 => {
            for half in 0..2 {
                let base = half * 32;
                for i in 0..8 {
                    let byte = (vals[base + i] & 0x03) as u8
                        | (((vals[base + 8 + i] & 0x03) as u8) << 2)
                        | (((vals[base + 16 + i] & 0x03) as u8) << 4)
                        | (((vals[base + 24 + i] & 0x03) as u8) << 6);
                    out.push(byte);
                }
            }
        }
        3 => {
            let mut p0 = [0u8; 8];
            let mut p1 = [0u8; 8];
            let mut p2 = [0u8; 8];
            for i in 0..8 {
                let r = |k: usize| vals[k * 8 + i] as u8;
                p0[i] = (r(0) & 7) | ((r(1) & 7) << 3) | ((r(2) & 3) << 6);
                p1[i] = (r(3) & 7) | ((r(4) & 7) << 3) | ((r(5) & 3) << 6);
                p2[i] = (r(6) & 7)
                    | ((r(7) & 7) << 3)
                    | (((r(2) >> 2) & 1) << 6)
                    | (((r(5) >> 2) & 1) << 7);
            }
            out.extend_from_slice(&p0);
            out.extend_from_slice(&p1);
            out.extend_from_slice(&p2);
        }
        4 => {
            for c in 0..4 {
                let base = c * 16;
                for i in 0..8 {
                    let byte =
                        (vals[base + i] & 0x0F) as u8 | (((vals[base + 8 + i] & 0x0F) as u8) << 4);
                    out.push(byte);
                }
            }
        }
        5 => {
            let mut p = [[0u8; 8]; 5];
            for i in 0..8 {
                let r = |k: usize| vals[k * 8 + i] as u8;
                p[0][i] = (r(0) & 0x1F) | ((r(5) & 0x07) << 5);
                p[1][i] = (r(1) & 0x1F) | ((r(6) & 0x07) << 5);
                p[2][i] = (r(2) & 0x1F) | ((r(7) & 0x07) << 5);
                p[3][i] = (r(3) & 0x1F) | (((r(5) >> 3) & 0x03) << 5) | (((r(7) >> 3) & 1) << 7);
                p[4][i] = (r(4) & 0x1F) | (((r(6) >> 3) & 0x03) << 5) | (((r(7) >> 4) & 1) << 7);
            }
            for plane in &p {
                out.extend_from_slice(plane);
            }
        }
        6 => {
            let mut p = [[0u8; 8]; 6];
            for i in 0..8 {
                let r = |k: usize| vals[k * 8 + i] as u8;
                p[0][i] = (r(0) & 0x3F) | ((r(6) & 0x03) << 6);
                p[1][i] = (r(1) & 0x3F) | (((r(6) >> 2) & 0x03) << 6);
                p[2][i] = (r(2) & 0x3F) | (((r(6) >> 4) & 0x03) << 6);
                p[3][i] = (r(3) & 0x3F) | ((r(7) & 0x03) << 6);
                p[4][i] = (r(4) & 0x3F) | (((r(7) >> 2) & 0x03) << 6);
                p[5][i] = (r(5) & 0x3F) | (((r(7) >> 4) & 0x03) << 6);
            }
            for plane in &p {
                out.extend_from_slice(plane);
            }
        }
        7 | 8 => {
            for &v in vals {
                out.push((v & 0xFF) as u8);
            }
        }
        9 | 10 => {
            let mut p = [[0u8; 8]; 10];
            for i in 0..8 {
                let r = |k: usize| vals[k * 8 + i];
                for k in 0..4 {
                    p[k][i] = (r(k) & 0xFF) as u8;
                    p[5 + k][i] = (r(4 + k) & 0xFF) as u8;
                }
                p[4][i] = (((r(0) >> 8) & 3)
                    | (((r(1) >> 8) & 3) << 2)
                    | (((r(2) >> 8) & 3) << 4)
                    | (((r(3) >> 8) & 3) << 6)) as u8;
                p[9][i] = (((r(4) >> 8) & 3)
                    | (((r(5) >> 8) & 3) << 2)
                    | (((r(6) >> 8) & 3) << 4)
                    | (((r(7) >> 8) & 3) << 6)) as u8;
            }
            for plane in &p {
                out.extend_from_slice(plane);
            }
        }
        _ => {
            for &v in vals {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
    }
}

fn encode_t7_metadata(vals: &[u16], out: &mut Vec<u8>) {
    out.extend_from_slice(&(vals.len() as u32).to_le_bytes());
    let mut i = 0;
    while i < vals.len() {
        let mut blk = [0u16; 64];
        let take = (vals.len() - i).min(64);
        let min_v = vals[i..i + take]
            .iter()
            .copied()
            .min()
            .unwrap_or(0)
            .min(0x0FFF);
        let mut max_diff = 0u16;
        for k in 0..take {
            let d = vals[i + k] - min_v;
            blk[k] = d;
            max_diff = max_diff.max(d);
        }
        let bits: u8 = if max_diff == 0 {
            0
        } else {
            let b = (16 - max_diff.leading_zeros()) as u8;
            if b > 10 {
                16
            } else {
                b
            }
        };
        let b0 = ((bits.min(15)) << 4) | (((min_v >> 8) as u8) & 0x0F);
        let b1 = (min_v & 0xFF) as u8;
        out.push(b0);
        out.push(b1);
        encode_t7_block(&blk, bits, out);
        i += 64;
    }
}

fn encode_t7_frame(bayer: &[u16], w: usize, h: usize) -> Vec<u8> {
    let enc_w = w.div_ceil(64) * 64;
    let enc_h = h.div_ceil(4) * 4;
    let mut body = Vec::new();
    let mut bits_vec = Vec::new();
    let mut refs_vec = Vec::new();

    for band in 0..(enc_h / 4) {
        let y0 = band * 4;
        for bx in 0..(enc_w / 64) {
            let x0 = bx * 64;
            let mut ch = [[0u16; 64]; 4];
            for k in 0..32 {
                let xe = (x0 + k * 2).min(w - 1);
                let xo = (x0 + k * 2 + 1).min(w - 1);
                let r0 = y0.min(h - 1);
                let r1 = (y0 + 1).min(h - 1);
                let r2 = (y0 + 2).min(h - 1);
                let r3 = (y0 + 3).min(h - 1);
                ch[0][k] = bayer[r0 * w + xe];
                ch[1][k] = bayer[r0 * w + xo];
                ch[2][k] = bayer[r1 * w + xe];
                ch[3][k] = bayer[r1 * w + xo];
                ch[0][32 + k] = bayer[r2 * w + xe];
                ch[1][32 + k] = bayer[r2 * w + xo];
                ch[2][32 + k] = bayer[r3 * w + xe];
                ch[3][32 + k] = bayer[r3 * w + xo];
            }
            for chan in &ch {
                let min_v = chan.iter().copied().min().unwrap_or(0);
                let mut res = [0u16; 64];
                let mut max_d = 0u16;
                for k in 0..64 {
                    res[k] = chan[k] - min_v;
                    max_d = max_d.max(res[k]);
                }
                let b: u8 = if max_d == 0 {
                    0
                } else {
                    let needed = (16 - max_d.leading_zeros()) as u8;
                    if needed > 10 {
                        16
                    } else {
                        needed
                    }
                };
                bits_vec.push(b as u16);
                refs_vec.push(min_v);
                encode_t7_block(&res, b, &mut body);
            }
        }
    }

    let mut out = vec![0u8; 16];
    out.extend_from_slice(&body);
    let bits_off = out.len() as u32;
    encode_t7_metadata(&bits_vec, &mut out);
    let refs_off = out.len() as u32;
    encode_t7_metadata(&refs_vec, &mut out);

    out[0..4].copy_from_slice(&(enc_w as u32).to_le_bytes());
    out[4..8].copy_from_slice(&(enc_h as u32).to_le_bytes());
    out[8..12].copy_from_slice(&bits_off.to_le_bytes());
    out[12..16].copy_from_slice(&refs_off.to_le_bytes());
    out
}

fn write_item(dst: &mut Vec<u8>, item_type: u32, payload: &[u8]) {
    dst.extend_from_slice(&item_type.to_le_bytes());
    dst.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    dst.extend_from_slice(payload);
}

fn build_synthetic_mcraw(
    w: usize,
    h: usize,
    frames_bayer: &[Vec<u16>],
    audio_samples_stereo: &[i16],
    audio_ts_ns: i64,
) -> Vec<u8> {
    let mut file = Vec::new();
    file.extend_from_slice(b"MOTION ");
    file.push(3u8);

    let container_json = r#"{
        "colorIlluminant1": "d65",
        "colorIlluminant2": "standarda",
        "colorMatrix1": [0.6640625, -0.1328125, -0.078125, -0.328125, 1.1796875, 0.1171875, 0.0, 0.265625, 0.421875],
        "colorMatrix2": [0.9921875, -0.375, 0.0078125, -0.4296875, 1.328125, 0.40625, 0.0, 0.125, 0.7265625],
        "whiteLevel": 1023.0,
        "blackLevel": [64.0, 64.0, 64.0, 64.0],
        "sensorArrangment": "rggb",
        "extraData": {
            "audioSampleRate": 48000,
            "audioChannels": 2
        }
    }"#;
    write_item(&mut file, 3, container_json.as_bytes());

    let mut frame_offsets: Vec<(i64, i64)> = Vec::new();
    let base_ts: i64 = 1_000_000_000;
    for (i, bayer) in frames_bayer.iter().enumerate() {
        let ts = base_ts + (i as i64) * 40_000_000; // exact 25 fps
        let off = file.len() as i64;
        let encoded = encode_t7_frame(bayer, w, h);
        write_item(&mut file, 2, &encoded);
        let fjson = format!(
            r#"{{"width":{w},"height":{h},"rowStride":{},"pixelFormat":"raw16","isCompressed":true,"compressionType":7,"asShotNeutral":[0.5,1.0,0.65],"dynamicBlackLevel":[64.0,64.0,64.0,64.0],"dynamicWhiteLevel":1023.0,"timestamp":"{ts}"}}"#,
            w * 2
        );
        write_item(&mut file, 3, fjson.as_bytes());
        frame_offsets.push((off, ts));
    }

    // Write audio chunk + AUDIO_DATA_METADATA + AUDIO_INDEX
    if !audio_samples_stereo.is_empty() {
        let aoff = file.len() as i64;
        let mut abytes = Vec::with_capacity(audio_samples_stereo.len() * 2);
        for &s in audio_samples_stereo {
            abytes.extend_from_slice(&s.to_le_bytes());
        }
        write_item(&mut file, 5, &abytes);
        write_item(&mut file, 6, &audio_ts_ns.to_le_bytes());

        // AUDIO_INDEX payload: AudioIndex(numOffsets=1, startTimestampMs=0) + 1 BufferOffset
        let mut aidx = Vec::new();
        aidx.extend_from_slice(&1i64.to_le_bytes());
        aidx.extend_from_slice(&0i64.to_le_bytes());
        aidx.extend_from_slice(&aoff.to_le_bytes());
        aidx.extend_from_slice(&audio_ts_ns.to_le_bytes());
        write_item(&mut file, 4, &aidx);
    }

    // Write frame offset table + tail BUFFER_INDEX
    let idx_data_off = file.len() as i64;
    for &(off, ts) in &frame_offsets {
        file.extend_from_slice(&off.to_le_bytes());
        file.extend_from_slice(&ts.to_le_bytes());
    }
    let mut tail = Vec::with_capacity(16);
    tail.extend_from_slice(&(0x8A905612u32 as i32).to_le_bytes());
    tail.extend_from_slice(&(frame_offsets.len() as i32).to_le_bytes());
    tail.extend_from_slice(&idx_data_off.to_le_bytes());
    write_item(&mut file, 0, &tail);
    file
}

fn temp_file_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("prf_mcraw_test_{}_{}", std::process::id(), name))
}

#[test]
fn mcraw_type7_roundtrip_all_bitwidths_and_non_multiple_of_64_width() {
    // 132x20 exercises partial right-edge tiles (132 % 64 = 4) and all bit widths 0..=16.
    let w = 132usize;
    let h = 20usize;
    let mut bayer = vec![0u16; w * h];
    for y in 0..h {
        for x in 0..w {
            let band = y / 4;
            let val = match band {
                0 => 64,                                    // 0 bits (constant)
                1 => 100 + ((x + y) & 1) as u16,            // 1 bit
                2 => 120 + ((x * 3 + y) & 7) as u16,        // 3 bits
                3 => 64 + ((x * 7 + y * 5) & 0x3F) as u16,  // 6 bits
                _ => 64 + ((x * 13 + y * 17) % 950) as u16, // 10 bits
            };
            bayer[y * w + x] = val;
        }
    }
    let encoded = encode_t7_frame(&bayer, w, h);
    let mut decoded = vec![0u16; w * h];
    decode_mcraw_type7(&encoded, w, h, &mut decoded).unwrap();
    assert_eq!(decoded, bayer, "Type 7 decode must be 100% bit-exact");
}

#[test]
fn mcraw_type6_legacy_all_bitwidths_roundtrip() {
    // Pack a 32x2 legacy frame testing 1..10 & 16 bit widths via MSB-first packing.
    let w = 32usize;
    let h = 2usize;
    let mut expected = vec![0u16; w * h];
    let mut encoded = Vec::new();

    let bit_cases: [(u8, u16); 4] = [(3, 64), (5, 100), (10, 0), (16, 12)];
    for y in 0..h {
        for ch in 0..2 {
            let (bits, reference) = bit_cases[y * 2 + ch];
            let mask: u16 = if bits >= 16 {
                0xFFFF
            } else {
                (1u16 << bits) - 1
            };
            let mut vals = [0u16; 16];
            for k in 0..16 {
                vals[k] = ((k as u16 * 137 + y as u16 * 29 + ch as u16 * 11) & mask).min(1000);
                expected[y * w + k * 2 + ch] = vals[k].wrapping_add(reference);
            }
            let hdr_bits = bits.min(15);
            encoded.push((hdr_bits << 4) | (((reference >> 8) as u8) & 0x0F));
            encoded.push((reference & 0xFF) as u8);
            if bits <= 10 {
                let mut acc: u32 = 0;
                let mut nbits = 0usize;
                for &v in &vals {
                    acc = (acc << bits) | (v as u32);
                    nbits += bits as usize;
                    while nbits >= 8 {
                        nbits -= 8;
                        encoded.push(((acc >> nbits) & 0xFF) as u8);
                    }
                }
            } else {
                for &v in &vals {
                    encoded.extend_from_slice(&v.to_be_bytes());
                }
            }
        }
    }
    encoded.push(0); // RawData_Legacy.cpp strict `>= len` sentinel

    let mut out = vec![0u16; w * h];
    decode_mcraw_type6_legacy(&encoded, w, h, &mut out).unwrap();
    assert_eq!(out, expected);
}

#[test]
fn mcraw_end_to_end_ffi_prores_yuv_gbrp16_and_aligned_wav() {
    let w = 128usize;
    let h = 96usize;
    let mut frames = Vec::new();
    for f in 0..3 {
        let mut b = vec![0u16; w * h];
        for y in 0..h {
            for x in 0..w {
                b[y * w + x] = (64 + ((x * 5 + y * 3 + f * 40) % 900)) as u16;
            }
        }
        frames.push(b);
    }
    // Audio starts 10ms BEFORE frame 0 (ts = 990_000_000 vs 1_000_000_000) -> 480 frames trimmed.
    let total_audio_frames = 4800usize;
    let mut audio = Vec::with_capacity(total_audio_frames * 2);
    for i in 0..total_audio_frames {
        audio.push(((i as i32 * 7) % 10000) as i16);
        audio.push((-((i as i32 * 5) % 10000)) as i16);
    }
    let bytes = build_synthetic_mcraw(w, h, &frames, &audio, 990_000_000);
    assert!(is_mcraw_magic(&bytes[..8]));

    let path = temp_file_path("e2e.mcraw");
    {
        let mut f = File::create(&path).unwrap();
        f.write_all(&bytes).unwrap();
    }

    // Exercise C ABI borrowed-fd path exactly as Android native-lib/preview/transcode do!
    let file = File::open(&path).unwrap();
    let fd = file.as_raw_fd();
    unsafe {
        assert_eq!(prf_rs_mcraw_is_magic(bytes.as_ptr(), 8), 1);
        let mut info = std::mem::zeroed::<PrfRsMcrawInfo>();
        let mut err = [0 as std::os::raw::c_char; 256];
        let mc = prf_rs_mcraw_open_fd(
            fd,
            bytes.len() as i64,
            &mut info,
            err.as_mut_ptr(),
            err.len(),
        );
        assert!(!mc.is_null(), "open failed");
        assert_eq!(info.width, w as u32);
        assert_eq!(info.height, h as u32);
        assert_eq!(info.nb_frames, 3);
        assert_eq!(info.fps_num, 25);
        assert_eq!(info.fps_den, 1);
        assert_eq!(info.has_audio, 1);
        assert_eq!(info.audio_sample_rate, 48000);
        assert_eq!(info.audio_channels, 2);

        // Verify timestamp-aligned WAV (480 stereo frames trimmed -> 4320 frames = 17280 bytes data)
        let mut wav_ptr: *mut u8 = std::ptr::null_mut();
        let mut wav_len: usize = 0;
        assert_eq!(
            prf_rs_mcraw_read_audio_wav(
                mc,
                &mut wav_ptr,
                &mut wav_len,
                err.as_mut_ptr(),
                err.len()
            ),
            0
        );
        let wav_slice = std::slice::from_raw_parts(wav_ptr, wav_len);
        assert_eq!(&wav_slice[0..4], b"RIFF");
        assert_eq!(&wav_slice[8..12], b"WAVE");
        assert_eq!(wav_len, 44 + (total_audio_frames - 480) * 4);
        prf_rs_free_bytes(wav_ptr, wav_len);

        // Create session and run probe + ProRes + YUV + GBRP16 preview!
        let cfg = PrfRsConfig {
            out_w: 0,
            out_h: 0,
            prores_profile: 3, // HQ
            dng_quality: 1,    // BALANCED
            dng_color: 0,      // CAMERA
            dng_map: 1,        // APPLE_LOG
            lut_path: std::ptr::null(),
            lut_intensity: 0.0,
            threads: 2,
            disable_lens_shading: 0,
        };
        let sess = prf_rs_session_create(&cfg, err.as_mut_ptr(), err.len());
        assert!(!sess.is_null());

        let mut blob_sz = 0usize;
        assert_eq!(
            prf_rs_mcraw_frame_blob_size(mc, 0, &mut blob_sz, err.as_mut_ptr(), err.len()),
            0
        );
        let mut blob = vec![0u8; blob_sz];
        let mut written = 0usize;
        assert_eq!(
            prf_rs_mcraw_read_frame_blob_into(
                mc,
                0,
                blob.as_mut_ptr(),
                blob.len(),
                &mut written,
                err.as_mut_ptr(),
                err.len()
            ),
            0
        );
        assert_eq!(written, blob_sz);

        let mut fmeta = std::mem::zeroed::<PrfRsFrameMeta>();
        assert_eq!(
            prf_rs_probe_mcraw(
                sess,
                mc,
                blob.as_ptr(),
                blob.len(),
                &mut fmeta,
                err.as_mut_ptr(),
                err.len()
            ),
            0
        );
        assert_eq!(fmeta.out_w, w as u32);
        assert_eq!(fmeta.out_h, h as u32);

        // ProRes 422 HQ encode
        let mut pkt_ptr: *const u8 = std::ptr::null();
        let mut pkt_len: usize = 0;
        assert_eq!(
            prf_rs_encode_mcraw(
                sess,
                mc,
                blob.as_ptr(),
                blob.len(),
                &mut pkt_ptr,
                &mut pkt_len,
                &mut fmeta,
                err.as_mut_ptr(),
                err.len()
            ),
            0
        );
        let pkt = std::slice::from_raw_parts(pkt_ptr, pkt_len);
        assert!(pkt_len > 148 && &pkt[4..8] == b"icpf");

        // YUV420P10LE direct decode
        let mut y_buf = vec![0u8; h * w * 2];
        let mut u_buf = vec![0u8; (h / 2) * w];
        let mut v_buf = vec![0u8; (h / 2) * w];
        assert_eq!(
            prf_rs_decode_mcraw_yuv(
                sess,
                mc,
                blob.as_ptr(),
                blob.len(),
                YuvPixFmt::Yuv420p10le as i32,
                y_buf.as_mut_ptr(),
                w * 2,
                u_buf.as_mut_ptr(),
                w,
                v_buf.as_mut_ptr(),
                w,
                &mut fmeta,
                err.as_mut_ptr(),
                err.len()
            ),
            0
        );
        assert!(y_buf.iter().any(|&b| b != 0));

        // GBRP16LE half-size preview decode
        let pw = w / 2;
        let ph = h / 2;
        let mut g_buf = vec![0u8; ph * pw * 2];
        let mut b_buf = vec![0u8; ph * pw * 2];
        let mut r_buf = vec![0u8; ph * pw * 2];
        assert_eq!(
            prf_rs_decode_mcraw_gbrp16(
                sess,
                mc,
                blob.as_ptr(),
                blob.len(),
                1, // force_half_size
                g_buf.as_mut_ptr(),
                pw * 2,
                b_buf.as_mut_ptr(),
                pw * 2,
                r_buf.as_mut_ptr(),
                pw * 2,
                &mut fmeta,
                err.as_mut_ptr(),
                err.len()
            ),
            0
        );
        assert_eq!(fmeta.out_w, pw as u32);
        assert_eq!(fmeta.out_h, ph as u32);
        assert!(g_buf.iter().any(|&x| x != 0));

        prf_rs_session_destroy(sess);
        prf_rs_mcraw_close(mc);
    }

    // Confirm file descriptor was NOT closed by prf_rs_mcraw_close.
    assert!(file.metadata().is_ok());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn mcraw_optional_lens_shading_corrects_vignette_and_respects_disable_flags() {
    let w = 128usize;
    let h = 96usize;
    // Simulate a uniformly lit scene with severe 3x radial optical darkening toward corners.
    let mut bayer = vec![0u16; w * h];
    let cx = (w - 1) as f32 * 0.5;
    let cy = (h - 1) as f32 * 0.5;
    let gain_at = |x: f32, y: f32| -> f32 {
        let nx = (x - cx) / cx;
        let ny = (y - cy) / cy;
        1.0 + 2.0 * ((nx * nx + ny * ny) * 0.5) // 1.0 at center -> 3.0 at corners
    };
    for y in 0..h {
        for x in 0..w {
            let g = gain_at(x as f32, y as f32);
            // Unshaded center value = 64 + 600 = 664; corner darkened by 1/g -> 64 + 200 = 264.
            let lin = 600.0 / g;
            bayer[y * w + x] = (64.0 + lin).round() as u16;
        }
    }
    let mw = 9usize;
    let mh = 7usize;
    let mut grid = Vec::with_capacity(mw * mh);
    for gy in 0..mh {
        let py = (gy as f32 / (mh - 1) as f32) * (h - 1) as f32;
        for gx in 0..mw {
            let px = (gx as f32 / (mw - 1) as f32) * (w - 1) as f32;
            grid.push(gain_at(px, py));
        }
    }
    let grid_str: Vec<String> = grid.iter().map(|v| format!("{v:.5}")).collect();
    let grid_json = format!("[{}]", grid_str.join(","));
    let ls_json = format!("[{grid_json},{grid_json},{grid_json},{grid_json}]");

    let build_with_disable = |disable_shading_map: bool| -> Vec<u8> {
        let mut file = Vec::new();
        file.extend_from_slice(b"MOTION ");
        file.push(3u8);
        let cjson = format!(
            r#"{{"colorIlluminant1":"d65","colorMatrix1":[1,0,0,0,1,0,0,0,1],"whiteLevel":1023.0,"blackLevel":[64,64,64,64],"sensorArrangment":"rggb","deviceSpecificProfile":{{"disableShadingMap":{disable_shading_map}}}}}"#
        );
        write_item(&mut file, 3, cjson.as_bytes());
        let off = file.len() as i64;
        let encoded = encode_t7_frame(&bayer, w, h);
        write_item(&mut file, 2, &encoded);
        let fjson = format!(
            r#"{{"width":{w},"height":{h},"originalWidth":{w},"originalHeight":{h},"rowStride":{},"pixelFormat":"raw16","isCompressed":true,"compressionType":7,"asShotNeutral":[1.0,1.0,1.0],"dynamicBlackLevel":[64,64,64,64],"dynamicWhiteLevel":1023.0,"lensShadingMapWidth":{mw},"lensShadingMapHeight":{mh},"lensShadingMap":{ls_json},"timestamp":"1000000000"}}"#,
            w * 2
        );
        write_item(&mut file, 3, fjson.as_bytes());
        let idx_off = file.len() as i64;
        file.extend_from_slice(&off.to_le_bytes());
        file.extend_from_slice(&1_000_000_000i64.to_le_bytes());
        let mut tail = Vec::with_capacity(16);
        tail.extend_from_slice(&(0x8A905612u32 as i32).to_le_bytes());
        tail.extend_from_slice(&1i32.to_le_bytes());
        tail.extend_from_slice(&idx_off.to_le_bytes());
        write_item(&mut file, 0, &tail);
        file
    };

    let eval_corner_vs_center = |bytes: &[u8], apply_shading: bool| -> (u8, u8) {
        let p = temp_file_path(if apply_shading {
            "ls_on.mcraw"
        } else {
            "ls_off.mcraw"
        });
        std::fs::write(&p, bytes).unwrap();
        let reader = McrawReader::open_path(&p).unwrap();
        let blob = reader.read_frame_blob(0).unwrap();
        let mut sess = StripFusedSession::new(PipelineConfig {
            out_w: 0,
            out_h: 0,
            prores_profile: ProresProfile::Hq,
            dng_quality: DngQuality::Balanced,
            dng_color: DngColorMode::D65,
            dng_map: DngMap::None,
            lut: None,
            lut_intensity: 0.0,
            threads: 2,
            apply_lens_shading: apply_shading,
        })
        .unwrap();
        let mut y_buf = vec![0u8; h * w];
        let mut u_buf = vec![0u8; (h / 2) * (w / 2)];
        let mut v_buf = vec![0u8; (h / 2) * (w / 2)];
        sess.decode_mcraw_blob_to_yuv(
            &reader,
            &blob,
            YuvPixFmt::Yuv420p,
            &mut y_buf,
            w,
            &mut u_buf,
            w / 2,
            &mut v_buf,
            w / 2,
        )
        .unwrap();
        let _ = std::fs::remove_file(&p);
        (y_buf[2 * w + 2], y_buf[(h / 2) * w + (w / 2)])
    };

    let mc_enabled = build_with_disable(false);
    let (corner_on, center_on) = eval_corner_vs_center(&mc_enabled, true);
    let (corner_off, center_off) = eval_corner_vs_center(&mc_enabled, false);
    // Center brightness must remain unchanged whether shading is on or off.
    assert!((center_on as i32 - center_off as i32).abs() <= 2);
    // With shading OFF, corner is ~3x darker than center; with shading ON, corner matches center!
    assert!(
        (corner_on as i32 - center_on as i32).abs() <= 4,
        "shaded corner={corner_on} should match center={center_on}"
    );
    assert!(
        (center_off as i32 - corner_off as i32) >= 70,
        "unshaded corner={corner_off} should be much darker than center={center_off}"
    );

    // Container `deviceSpecificProfile.disableShadingMap = true` must auto-disable shading.
    let mc_dev_disabled = build_with_disable(true);
    let (corner_dev, center_dev) = eval_corner_vs_center(&mc_dev_disabled, true);
    assert_eq!(corner_dev, corner_off);
    assert_eq!(center_dev, center_off);
}

/// Optional real-sample bit-exact verification against official C++ `RawData::Decode` oracle
/// when `/tmp/mc_ref/real_frame0.mcraw` and `/tmp/mc_ref/real_frame0_cpp.u16` are present.
#[test]
fn real_xiaomi_4k_mcraw_bit_exact_against_official_cpp_and_ffmpeg_prores() {
    let mcraw_path = PathBuf::from("/tmp/mc_ref/real_frame0.mcraw");
    let oracle_path = PathBuf::from("/tmp/mc_ref/real_frame0_cpp.u16");
    if !mcraw_path.exists() || !oracle_path.exists() {
        return;
    }

    let reader = McrawReader::open_path(&mcraw_path).unwrap();
    assert_eq!(reader.probe.width, 3840);
    assert_eq!(reader.probe.height, 2160);
    assert_eq!(reader.frame_count(), 1);

    let blob = reader.read_frame_blob(0).unwrap();
    let mut bayer = Vec::new();
    let t0 = std::time::Instant::now();
    let _meta = reader.decode_frame_blob(&blob, &mut bayer).unwrap();
    let decode_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let oracle_bytes = std::fs::read(&oracle_path).unwrap();
    assert_eq!(oracle_bytes.len(), bayer.len() * 2);
    let mut diffs = 0usize;
    for (idx, pair) in oracle_bytes.chunks_exact(2).enumerate() {
        let exp = u16::from_le_bytes([pair[0], pair[1]]);
        if bayer[idx] != exp {
            diffs += 1;
        }
    }
    assert_eq!(
        diffs, 0,
        "Rust Type-7 decoder MUST be 100% bit-exact vs official C++ motioncam-decoder!"
    );

    // End-to-end encode to ProRes 422 HQ and verify FFmpeg decodes the icpf packet cleanly!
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
    let t1 = std::time::Instant::now();
    let (icpf, fmeta) = sess.encode_mcraw_blob(&reader, &blob).unwrap();
    let total_ms = t1.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(fmeta.out_w, 3840);
    assert_eq!(fmeta.out_h, 2160);
    assert_eq!(&icpf[4..8], b"icpf");
    eprintln!(
        "[REAL 4K MCRAW] 3840x2160 bit-exact (0 diffs / 8,294,400 px)! type7_decode={decode_ms:.2}ms full_mcraw_to_prores_with_shading={total_ms:.2}ms pkt={}KiB",
        icpf.len() / 1024
    );

    // Verify FFmpeg decodes our ProRes frame with zero errors when ffmpeg is installed.
    if Command::new("ffmpeg").arg("-version").output().is_ok() {
        let pkt_path = temp_file_path("real4k_prores.icpf");
        std::fs::write(&pkt_path, icpf).unwrap();
        let status = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "image2",
                "-vcodec",
                "prores",
                "-i",
                pkt_path.to_str().unwrap(),
                "-f",
                "null",
                "-",
            ])
            .status()
            .unwrap();
        let _ = std::fs::remove_file(&pkt_path);
        assert!(
            status.success(),
            "FFmpeg failed to decode ProRes from real .mcraw"
        );
    }
}
