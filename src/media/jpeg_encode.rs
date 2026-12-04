//! Baseline JPEG encoder (ITU-T T.81, Annex K tables).
//!
//! 8-bit, 4:4:4 (no chroma subsampling), one scan, standard Huffman tables.
//! Enough to write still `.jpg` files and MJPEG AVI frames without any external
//! codec. Alpha is ignored (JPEG has no alpha channel).

use super::png::Image;
use crate::util::{LogicError, Result};
use std::sync::OnceLock;

const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27,
    20, 13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58,
    59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

const LUMA_Q: [u8; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69,
    56, 14, 17, 22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81,
    104, 113, 92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];

const CHROMA_Q: [u8; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99,
    99, 47, 66, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

const DC_LUMA_BITS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
const DC_LUMA_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
const DC_CHROMA_BITS: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
const DC_CHROMA_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

const AC_LUMA_BITS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7d];
#[rustfmt::skip]
const AC_LUMA_VALS: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61,
    0x07, 0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52,
    0xd1, 0xf0, 0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25,
    0x26, 0x27, 0x28, 0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45,
    0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64,
    0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x83,
    0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99,
    0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6,
    0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3,
    0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8,
    0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
];

const AC_CHROMA_BITS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77];
#[rustfmt::skip]
const AC_CHROMA_VALS: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61,
    0x71, 0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33,
    0x52, 0xf0, 0x15, 0x62, 0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18,
    0x19, 0x1a, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44,
    0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63,
    0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a,
    0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97,
    0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4,
    0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca,
    0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7,
    0xe8, 0xe9, 0xea, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
];

struct Huff {
    code: [u16; 256],
    size: [u8; 256],
}

fn build_huff(bits: &[u8; 16], vals: &[u8]) -> Huff {
    let mut h = Huff {
        code: [0; 256],
        size: [0; 256],
    };
    let mut code = 0u16;
    let mut k = 0usize;
    for (i, &count) in bits.iter().enumerate() {
        for _ in 0..count {
            let v = vals[k] as usize;
            h.code[v] = code;
            h.size[v] = (i + 1) as u8;
            code = code.wrapping_add(1);
            k += 1;
        }
        code <<= 1;
    }
    h
}

struct Tables {
    dc_luma: Huff,
    ac_luma: Huff,
    dc_chroma: Huff,
    ac_chroma: Huff,
    luma_q: [u8; 64],
    chroma_q: [u8; 64],
}

fn tables(quality: u8) -> Tables {
    let q = quality.clamp(1, 100) as u32;
    let scale = if q < 50 { 5000 / q } else { 200 - q * 2 };
    let mut luma_q = [0u8; 64];
    let mut chroma_q = [0u8; 64];
    for i in 0..64 {
        luma_q[i] = (((LUMA_Q[i] as u32 * scale + 50) / 100).clamp(1, 255)) as u8;
        chroma_q[i] = (((CHROMA_Q[i] as u32 * scale + 50) / 100).clamp(1, 255)) as u8;
    }
    Tables {
        dc_luma: build_huff(&DC_LUMA_BITS, &DC_LUMA_VALS),
        ac_luma: build_huff(&AC_LUMA_BITS, &AC_LUMA_VALS),
        dc_chroma: build_huff(&DC_CHROMA_BITS, &DC_CHROMA_VALS),
        ac_chroma: build_huff(&AC_CHROMA_BITS, &AC_CHROMA_VALS),
        luma_q,
        chroma_q,
    }
}

fn cos_table() -> &'static [[f32; 8]; 8] {
    static COS: OnceLock<[[f32; 8]; 8]> = OnceLock::new();
    COS.get_or_init(|| {
        let mut t = [[0f32; 8]; 8];
        for (u, row) in t.iter_mut().enumerate() {
            for (x, v) in row.iter_mut().enumerate() {
                *v = (((2 * x + 1) as f32) * u as f32 * std::f32::consts::PI / 16.0).cos();
            }
        }
        t
    })
}

/// Separable 8x8 forward DCT, natural row-major order.
fn fdct(block: &[f32; 64]) -> [f32; 64] {
    let cos = cos_table();
    let rc = |u: usize| if u == 0 { 0.5 / 2f32.sqrt() } else { 0.5 };
    let mut tmp = [0f32; 64];
    for y in 0..8 {
        for u in 0..8 {
            let mut s = 0f32;
            for x in 0..8 {
                s += block[y * 8 + x] * cos[u][x];
            }
            tmp[y * 8 + u] = s * rc(u);
        }
    }
    let mut out = [0f32; 64];
    for u in 0..8 {
        for v in 0..8 {
            let mut s = 0f32;
            for y in 0..8 {
                s += tmp[y * 8 + u] * cos[v][y];
            }
            out[v * 8 + u] = s * rc(v);
        }
    }
    out
}

fn magnitude(v: i32) -> u32 {
    let a = v.unsigned_abs();
    32 - a.leading_zeros()
}

fn amplitude(v: i32, s: u32) -> u32 {
    if v < 0 {
        (v + (1i32 << s) - 1) as u32
    } else {
        v as u32
    }
}

struct BitWriter {
    out: Vec<u8>,
    acc: u32,
    n: u32,
}

impl BitWriter {
    fn new() -> Self {
        BitWriter {
            out: Vec::new(),
            acc: 0,
            n: 0,
        }
    }

    fn put(&mut self, value: u32, len: u32) {
        if len == 0 {
            return;
        }
        self.acc = (self.acc << len) | value;
        self.n += len;
        while self.n >= 8 {
            self.n -= 8;
            let byte = ((self.acc >> self.n) & 0xff) as u8;
            self.out.push(byte);
            if byte == 0xff {
                self.out.push(0);
            }
        }
        self.acc &= (1u32 << self.n) - 1;
    }

    fn finish(mut self) -> Vec<u8> {
        if self.n > 0 {
            let pad = 8 - self.n;
            self.put((1u32 << pad) - 1, pad);
        }
        self.out
    }
}

fn encode_block(
    bw: &mut BitWriter,
    block: &[i32; 64],
    prev_dc: &mut i32,
    dc: &Huff,
    ac: &Huff,
) {
    // Category 11 is the largest DC symbol in the standard table. Advancing the
    // predictor by the clamped diff keeps the decoder in sync on pathological
    // block-to-block swings.
    let diff = (block[0] - *prev_dc).clamp(-2047, 2047);
    *prev_dc += diff;
    let s = magnitude(diff);
    bw.put(dc.code[s as usize] as u32, dc.size[s as usize] as u32);
    bw.put(amplitude(diff, s), s);

    let mut run = 0u32;
    for k in 1..64 {
        let v = block[ZIGZAG[k]];
        if v == 0 {
            run += 1;
            continue;
        }
        while run >= 16 {
            bw.put(ac.code[0xf0] as u32, ac.size[0xf0] as u32);
            run -= 16;
        }
        let s = magnitude(v);
        let sym = ((run << 4) | s) as usize;
        bw.put(ac.code[sym] as u32, ac.size[sym] as u32);
        bw.put(amplitude(v, s), s);
        run = 0;
    }
    if run > 0 {
        bw.put(ac.code[0] as u32, ac.size[0] as u32);
    }
}

fn quantize(raw: &[f32; 64], q: &[u8; 64]) -> [i32; 64] {
    let mut out = [0i32; 64];
    for i in 0..64 {
        let v = (raw[i] / q[i] as f32).round() as i32;
        // Standard AC tables stop at magnitude category 10.
        out[i] = if i == 0 { v } else { v.clamp(-1023, 1023) };
    }
    out
}

fn write_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn write_marker(out: &mut Vec<u8>, marker: u8) {
    out.push(0xff);
    out.push(marker);
}

fn write_dqt(out: &mut Vec<u8>, id: u8, q: &[u8; 64]) {
    let mut body = Vec::with_capacity(65);
    body.push(id & 15);
    for k in 0..64 {
        body.push(q[ZIGZAG[k]]);
    }
    write_marker(out, 0xdb);
    write_u16(out, (body.len() + 2) as u16);
    out.extend_from_slice(&body);
}

fn write_dht(out: &mut Vec<u8>, class: u8, id: u8, bits: &[u8; 16], vals: &[u8]) {
    let mut body = Vec::with_capacity(1 + 16 + vals.len());
    body.push((class << 4) | (id & 15));
    body.extend_from_slice(bits);
    body.extend_from_slice(vals);
    write_marker(out, 0xc4);
    write_u16(out, (body.len() + 2) as u16);
    out.extend_from_slice(&body);
}

/// Encode an RGB image as a baseline JPEG at `quality` (1..100).
pub fn encode(img: &Image, quality: u8) -> Result<Vec<u8>> {
    if img.width == 0 || img.height == 0 {
        return Err(LogicError::invalid("JPEG needs a non-empty image"));
    }
    let w = img.width as usize;
    let h = img.height as usize;
    let t = tables(quality);

    // Planar Y/Cb/Cr, level-shifted to [-128, 127].
    let mut y = vec![0f32; w * h];
    let mut cb = vec![0f32; w * h];
    let mut cr = vec![0f32; w * h];
    for i in 0..w * h {
        let p = &img.pixels[i * 4..i * 4 + 4];
        let (r, g, b) = (p[0] as f32, p[1] as f32, p[2] as f32);
        y[i] = 0.299 * r + 0.587 * g + 0.114 * b - 128.0;
        cb[i] = -0.168_736 * r - 0.331_264 * g + 0.5 * b;
        cr[i] = 0.5 * r - 0.418_688 * g - 0.081_312 * b;
    }

    let comps: [(&[f32], &[u8; 64], &Huff, &Huff); 3] = [
        (&y, &t.luma_q, &t.dc_luma, &t.ac_luma),
        (&cb, &t.chroma_q, &t.dc_chroma, &t.ac_chroma),
        (&cr, &t.chroma_q, &t.dc_chroma, &t.ac_chroma),
    ];

    let mut bw = BitWriter::new();
    let mut pred = [0i32; 3];
    let bx = (w + 7) / 8;
    let by = (h + 7) / 8;
    for byi in 0..by {
        for bxi in 0..bx {
            for (ci, (plane, q, dct, act)) in comps.iter().enumerate() {
                let mut block = [0f32; 64];
                for yy in 0..8 {
                    let sy = (byi * 8 + yy).min(h - 1);
                    for xx in 0..8 {
                        let sx = (bxi * 8 + xx).min(w - 1);
                        block[yy * 8 + xx] = plane[sy * w + sx];
                    }
                }
                let qblock = quantize(&fdct(&block), q);
                encode_block(&mut bw, &qblock, &mut pred[ci], dct, act);
            }
        }
    }
    let entropy = bw.finish();

    let mut out = Vec::with_capacity(entropy.len() + 700);
    write_marker(&mut out, 0xd8); // SOI

    // APP0 JFIF
    write_marker(&mut out, 0xe0);
    write_u16(&mut out, 16);
    out.extend_from_slice(b"JFIF\0");
    out.extend_from_slice(&[1, 1, 0, 0, 1, 0, 1, 0, 0]);

    write_dqt(&mut out, 0, &t.luma_q);
    write_dqt(&mut out, 1, &t.chroma_q);

    // SOF0
    write_marker(&mut out, 0xc0);
    let mut sof = Vec::with_capacity(15);
    sof.push(8);
    sof.extend_from_slice(&(h as u16).to_be_bytes());
    sof.extend_from_slice(&(w as u16).to_be_bytes());
    sof.push(3);
    for cid in 1..=3u8 {
        sof.push(cid);
        sof.push(0x11);
        sof.push(if cid == 1 { 0 } else { 1 });
    }
    write_u16(&mut out, (sof.len() + 2) as u16);
    out.extend_from_slice(&sof);

    write_dht(&mut out, 0, 0, &DC_LUMA_BITS, &DC_LUMA_VALS);
    write_dht(&mut out, 1, 0, &AC_LUMA_BITS, &AC_LUMA_VALS);
    write_dht(&mut out, 0, 1, &DC_CHROMA_BITS, &DC_CHROMA_VALS);
    write_dht(&mut out, 1, 1, &AC_CHROMA_BITS, &AC_CHROMA_VALS);

    // SOS: 3 components, all coefficients, first approximation.
    write_marker(&mut out, 0xda);
    let mut sos = Vec::with_capacity(10);
    sos.push(3);
    for cid in 1..=3u8 {
        sos.push(cid);
        sos.push(if cid == 1 { 0x00 } else { 0x11 });
    }
    sos.push(0);
    sos.push(63);
    sos.push(0);
    write_u16(&mut out, (sos.len() + 2) as u16);
    out.extend_from_slice(&sos);

    out.extend_from_slice(&entropy);
    write_marker(&mut out, 0xd9); // EOI
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::jpeg;

    fn gradient(w: u32, h: u32) -> Image {
        let mut img = Image::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                img.pixels[i] = (x * 255 / w.max(1)) as u8;
                img.pixels[i + 1] = (y * 255 / h.max(1)) as u8;
                img.pixels[i + 2] = ((x * 7 + y * 11) % 256) as u8;
                img.pixels[i + 3] = 255;
            }
        }
        img
    }

    #[test]
    fn roundtrip_is_close() {
        let img = gradient(32, 24);
        let data = encode(&img, 90).unwrap();
        assert_eq!(&data[..2], &[0xff, 0xd8]);
        assert_eq!(&data[data.len() - 2..], &[0xff, 0xd9]);
        let back = jpeg::decode(&data).unwrap();
        assert_eq!((back.width, back.height), (32, 24));
        let mut total = 0u64;
        let mut max = 0i32;
        for i in 0..(32 * 24) as usize {
            for c in 0..3 {
                let d = (img.pixels[i * 4 + c] as i32 - back.pixels[i * 4 + c] as i32).abs();
                total += d as u64;
                max = max.max(d);
            }
        }
        let mean = total as f64 / (32.0 * 24.0 * 3.0);
        assert!(mean < 6.0, "mean error {mean}");
        assert!(max < 40, "max error {max}");
    }

    #[test]
    fn flat_colour_roundtrips_exactly() {
        let mut img = Image::new(16, 16);
        for px in img.pixels.chunks_exact_mut(4) {
            px.copy_from_slice(&[200, 40, 10, 255]);
        }
        let back = jpeg::decode(&encode(&img, 95).unwrap()).unwrap();
        let px = back.pixel(8, 8);
        assert!((px[0] as i32 - 200).abs() <= 2, "{px:?}");
        assert!((px[1] as i32 - 40).abs() <= 2, "{px:?}");
        assert!((px[2] as i32 - 10).abs() <= 2, "{px:?}");
    }
}
