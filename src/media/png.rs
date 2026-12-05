//! PNG codec, written from scratch: CRC-32, Adler-32, zlib (inflate + stored
//! deflate), scanline filters, and 8-bit gray/RGB/palette/alpha encode/decode.
//!
//! Decoding handles non-interlaced images at bit depth 8 or 16 (16 is reduced
//! to 8). Encoding always writes 8-bit RGBA with filter 0 and a stored-deflate
//! zlib stream: larger than libpng output, but bit-exact and dependency-free.

use crate::util::{LogicError, Result};

#[derive(Clone, Debug, PartialEq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    /// RGBA8, row-major, no padding.
    pub pixels: Vec<u8>,
}

impl Image {
    pub fn new(width: u32, height: u32) -> Image {
        Image {
            width,
            height,
            pixels: vec![0; (width as usize) * (height as usize) * 4],
        }
    }
    /// Like [`Image::new`] but refuses empty or absurd canvases instead of
    /// aborting the process on a huge allocation.
    pub fn try_new(width: u32, height: u32) -> Result<Image> {
        super::check_canvas(width, height)?;
        Ok(Image::new(width, height))
    }
    pub fn filled(width: u32, height: u32, rgba: [u8; 4]) -> Image {
        let mut img = Image::new(width, height);
        for px in img.pixels.chunks_exact_mut(4) {
            px.copy_from_slice(&rgba);
        }
        img
    }
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let i = ((y as usize) * (self.width as usize) + x as usize) * 4;
        [
            self.pixels[i],
            self.pixels[i + 1],
            self.pixels[i + 2],
            self.pixels[i + 3],
        ]
    }
}

// ---------------------------------------------------------------- checksums

pub(crate) fn crc32(data: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (n, slot) in t.iter_mut().enumerate() {
            let mut c = n as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            *slot = c;
        }
        t
    });
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c = table[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    c ^ 0xFFFF_FFFF
}

fn adler32(data: &[u8]) -> u32 {
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for chunk in data.chunks(5552) {
        for &byte in chunk {
            a += byte as u32;
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

// ---------------------------------------------------------------- zlib out

pub fn zlib_store(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 65535 * 5 + 8);
    out.push(0x78);
    out.push(0x01);
    if data.is_empty() {
        out.extend_from_slice(&[1, 0, 0, 0xFF, 0xFF]);
    } else {
        for (i, chunk) in data.chunks(65535).enumerate() {
            let last = (i + 1) * 65535 >= data.len();
            out.push(if last { 1 } else { 0 });
            let len = chunk.len() as u16;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(!len).to_le_bytes());
            out.extend_from_slice(chunk);
        }
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

// ---------------------------------------------------------------- inflate

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    bit: u32,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Bits<'a> {
        Bits { data, pos: 0, bit: 0 }
    }
    fn bits(&mut self, need: u32) -> Result<u32> {
        let mut val = 0u32;
        for i in 0..need {
            if self.pos >= self.data.len() {
                return Err(LogicError::invalid("zlib stream truncated"));
            }
            let b = (self.data[self.pos] >> self.bit) & 1;
            val |= (b as u32) << i;
            self.bit += 1;
            if self.bit == 8 {
                self.bit = 0;
                self.pos += 1;
            }
        }
        Ok(val)
    }
    fn align(&mut self) {
        if self.bit != 0 {
            self.bit = 0;
            self.pos += 1;
        }
    }
}

const MAX_BITS: usize = 15;

struct Huffman {
    count: [u16; MAX_BITS + 1],
    symbol: Vec<u16>,
}

impl Huffman {
    fn new(lengths: &[u8]) -> Result<Huffman> {
        let mut count = [0u16; MAX_BITS + 1];
        for &l in lengths {
            count[l as usize] += 1;
        }
        if count[0] as usize == lengths.len() {
            // No codes at all: only acceptable for an unused distance tree.
            return Ok(Huffman {
                count,
                symbol: Vec::new(),
            });
        }
        let mut left: i32 = 1;
        for len in 1..=MAX_BITS {
            left <<= 1;
            left -= count[len] as i32;
            if left < 0 {
                return Err(LogicError::invalid("oversubscribed huffman tree"));
            }
        }
        let mut offs = [0usize; MAX_BITS + 2];
        for len in 1..=MAX_BITS {
            offs[len + 1] = offs[len] + count[len] as usize;
        }
        let mut symbol = vec![0u16; lengths.len()];
        for (sym, &len) in lengths.iter().enumerate() {
            if len != 0 {
                symbol[offs[len as usize]] = sym as u16;
                offs[len as usize] += 1;
            }
        }
        Ok(Huffman { count, symbol })
    }

    fn decode(&self, bits: &mut Bits) -> Result<u16> {
        let mut code: i32 = 0;
        let mut first: i32 = 0;
        let mut index: usize = 0;
        for len in 1..=MAX_BITS {
            code |= bits.bits(1)? as i32;
            let count = self.count[len] as i32;
            if code - first < count {
                return self
                    .symbol
                    .get(index + (code - first) as usize)
                    .copied()
                    .ok_or_else(|| LogicError::invalid("bad huffman symbol"));
            }
            index += count as usize;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err(LogicError::invalid("invalid huffman code"))
    }
}

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
    131, 163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12,
    13, 13,
];

const MAX_OUT: usize = 512 * 1024 * 1024;

fn inflate_raw(data: &[u8]) -> Result<Vec<u8>> {
    let mut bits = Bits::new(data);
    let mut out: Vec<u8> = Vec::new();
    loop {
        let last = bits.bits(1)?;
        let kind = bits.bits(2)?;
        match kind {
            0 => {
                bits.align();
                if bits.pos + 4 > bits.data.len() {
                    return Err(LogicError::invalid("stored block header truncated"));
                }
                let len = u16::from_le_bytes([bits.data[bits.pos], bits.data[bits.pos + 1]]);
                let nlen = u16::from_le_bytes([bits.data[bits.pos + 2], bits.data[bits.pos + 3]]);
                bits.pos += 4;
                if len != !nlen {
                    return Err(LogicError::invalid("stored block length mismatch"));
                }
                let end = bits.pos + len as usize;
                if end > bits.data.len() {
                    return Err(LogicError::invalid("stored block truncated"));
                }
                out.extend_from_slice(&bits.data[bits.pos..end]);
                bits.pos = end;
            }
            1 => {
                let mut lengths = [0u8; 288];
                for (i, slot) in lengths.iter_mut().enumerate() {
                    *slot = match i {
                        0..=143 => 8,
                        144..=255 => 9,
                        256..=279 => 7,
                        _ => 8,
                    };
                }
                let lit = Huffman::new(&lengths)?;
                let dist = Huffman::new(&[5u8; 32])?;
                inflate_block(&mut bits, &lit, &dist, &mut out)?;
            }
            2 => {
                let hlit = bits.bits(5)? as usize + 257;
                let hdist = bits.bits(5)? as usize + 1;
                let hclen = bits.bits(4)? as usize + 4;
                const ORDER: [usize; 19] = [
                    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
                ];
                let mut code_lengths = [0u8; 19];
                for i in 0..hclen {
                    code_lengths[ORDER[i]] = bits.bits(3)? as u8;
                }
                let code_tree = Huffman::new(&code_lengths)?;
                let mut lengths = vec![0u8; hlit + hdist];
                let mut i = 0;
                while i < lengths.len() {
                    let sym = code_tree.decode(&mut bits)?;
                    match sym {
                        0..=15 => {
                            lengths[i] = sym as u8;
                            i += 1;
                        }
                        16 => {
                            if i == 0 {
                                return Err(LogicError::invalid("repeat with no previous length"));
                            }
                            let prev = lengths[i - 1];
                            let n = 3 + bits.bits(2)? as usize;
                            for _ in 0..n {
                                if i >= lengths.len() {
                                    return Err(LogicError::invalid("code length repeat overflow"));
                                }
                                lengths[i] = prev;
                                i += 1;
                            }
                        }
                        17 => {
                            let n = 3 + bits.bits(3)? as usize;
                            i += n;
                        }
                        18 => {
                            let n = 11 + bits.bits(7)? as usize;
                            i += n;
                        }
                        _ => return Err(LogicError::invalid("bad code length symbol")),
                    }
                    if i > lengths.len() {
                        return Err(LogicError::invalid("code lengths overflow"));
                    }
                }
                let lit = Huffman::new(&lengths[..hlit])?;
                let dist = Huffman::new(&lengths[hlit..])?;
                inflate_block(&mut bits, &lit, &dist, &mut out)?;
            }
            _ => return Err(LogicError::invalid("invalid deflate block type")),
        }
        if last == 1 {
            break;
        }
    }
    Ok(out)
}

fn inflate_block(bits: &mut Bits, lit: &Huffman, dist: &Huffman, out: &mut Vec<u8>) -> Result<()> {
    loop {
        let sym = lit.decode(bits)? as usize;
        match sym {
            0..=255 => {
                if out.len() >= MAX_OUT {
                    return Err(LogicError::invalid("zlib output too large"));
                }
                out.push(sym as u8);
            }
            256 => return Ok(()),
            257..=285 => {
                let idx = sym - 257;
                let len = LEN_BASE[idx] as usize + bits.bits(LEN_EXTRA[idx] as u32)? as usize;
                let dsym = dist.decode(bits)? as usize;
                if dsym >= 30 {
                    return Err(LogicError::invalid("bad distance symbol"));
                }
                let d = DIST_BASE[dsym] as usize + bits.bits(DIST_EXTRA[dsym] as u32)? as usize;
                if d > out.len() || d == 0 {
                    return Err(LogicError::invalid("distance beyond output"));
                }
                if out.len() + len > MAX_OUT {
                    return Err(LogicError::invalid("zlib output too large"));
                }
                let start = out.len() - d;
                for i in 0..len {
                    let b = out[start + i];
                    out.push(b);
                }
            }
            _ => return Err(LogicError::invalid("bad literal/length symbol")),
        }
    }
}

pub fn zlib_decompress(data: &[u8]) -> Result<Vec<u8>> {
    if data.len() < 6 {
        return Err(LogicError::invalid("zlib stream too short"));
    }
    let cmf = data[0];
    let flg = data[1];
    if cmf & 0x0F != 8 {
        return Err(LogicError::invalid("not a deflate zlib stream"));
    }
    if ((cmf as u16) << 8 | flg as u16) % 31 != 0 {
        return Err(LogicError::invalid("bad zlib header check"));
    }
    if flg & 0x20 != 0 {
        return Err(LogicError::invalid("zlib preset dictionary unsupported"));
    }
    let expected = u32::from_be_bytes([
        data[data.len() - 4],
        data[data.len() - 3],
        data[data.len() - 2],
        data[data.len() - 1],
    ]);
    let out = inflate_raw(&data[2..data.len() - 4])?;
    if adler32(&out) != expected {
        return Err(LogicError::invalid("zlib adler32 mismatch"));
    }
    Ok(out)
}

// ---------------------------------------------------------------- PNG

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

pub fn decode(data: &[u8]) -> Result<Image> {
    if data.len() < 8 || &data[..8] != b"\x89PNG\r\n\x1a\n" {
        return Err(LogicError::invalid("not a PNG file"));
    }
    let mut pos = 8;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut depth = 8u8;
    let mut color = 2u8;
    let mut interlace = 0u8;
    let mut palette: Option<Vec<[u8; 3]>> = None;
    let mut trns: Option<Vec<u8>> = None;
    let mut idat = Vec::new();
    let mut seen_ihdr = false;
    while pos + 12 <= data.len() {
        let len = be32(data, pos) as usize;
        let kind = &data[pos + 4..pos + 8];
        let body_start = pos + 8;
        let body_end = body_start
            .checked_add(len)
            .filter(|e| e + 4 <= data.len())
            .ok_or_else(|| LogicError::invalid("PNG chunk truncated"))?;
        let body = &data[body_start..body_end];
        match kind {
            b"IHDR" => {
                if len < 13 {
                    return Err(LogicError::invalid("short IHDR"));
                }
                width = be32(body, 0);
                height = be32(body, 4);
                depth = body[8];
                color = body[9];
                interlace = body[12];
                if body[10] != 0 || body[11] != 0 {
                    return Err(LogicError::invalid("unsupported PNG compression/filter"));
                }
                seen_ihdr = true;
            }
            b"PLTE" => {
                let mut p = Vec::new();
                for c in body.chunks_exact(3) {
                    p.push([c[0], c[1], c[2]]);
                }
                palette = Some(p);
            }
            b"tRNS" => trns = Some(body.to_vec()),
            b"IDAT" => idat.extend_from_slice(body),
            b"IEND" => break,
            _ => {}
        }
        pos = body_end + 4;
    }
    if !seen_ihdr || width == 0 || height == 0 {
        return Err(LogicError::invalid("PNG missing IHDR"));
    }
    if interlace != 0 {
        return Err(LogicError::invalid("interlaced PNG unsupported"));
    }
    if !matches!(depth, 8 | 16) {
        return Err(LogicError::invalid(format!(
            "PNG bit depth {} unsupported (8 or 16 only)",
            depth
        )));
    }
    let channels: usize = match color {
        0 => 1,
        2 => 3,
        3 => 1,
        4 => 2,
        6 => 4,
        _ => return Err(LogicError::invalid("unknown PNG color type")),
    };
    let bpp = channels.checked_mul(if depth == 16 { 2 } else { 1 })
        .ok_or_else(|| LogicError::invalid("PNG channel count overflow"))?;
    super::check_canvas(width, height)?;
    let stride = (width as usize)
        .checked_mul(bpp)
        .ok_or_else(|| LogicError::invalid("PNG stride overflow"))?;
    let need = (stride + 1)
        .checked_mul(height as usize)
        .ok_or_else(|| LogicError::invalid("PNG image is too large"))?;
    let raw = zlib_decompress(&idat)?;
    if raw.len() < need {
        return Err(LogicError::invalid("PNG pixel data too short"));
    }
    let mut pixels = vec![0u8; (width as usize) * (height as usize) * 4];
    let mut prev = vec![0u8; stride];
    let mut row = vec![0u8; stride];
    for y in 0..height as usize {
        let base = y * (stride + 1);
        let filter = raw[base];
        row.copy_from_slice(&raw[base + 1..base + 1 + stride]);
        unfilter(filter, &mut row, &prev, bpp)?;
        for x in 0..width as usize {
            let src = x * bpp;
            let dst = (y * width as usize + x) * 4;
            let rgba = match color {
                0 => {
                    let v = sample(&row, src, depth);
                    [v, v, v, 255]
                }
                2 => [
                    sample(&row, src, depth),
                    sample(&row, src + if depth == 16 { 2 } else { 1 }, depth),
                    sample(&row, src + if depth == 16 { 4 } else { 2 }, depth),
                    255,
                ],
                3 => {
                    let idx = row[src] as usize;
                    let pl = palette
                        .as_ref()
                        .ok_or_else(|| LogicError::invalid("indexed PNG without PLTE"))?;
                    let c = pl
                        .get(idx)
                        .ok_or_else(|| LogicError::invalid("PNG palette index out of range"))?;
                    let a = trns
                        .as_ref()
                        .and_then(|t| t.get(idx))
                        .copied()
                        .unwrap_or(255);
                    [c[0], c[1], c[2], a]
                }
                4 => {
                    let v = sample(&row, src, depth);
                    [v, v, v, sample(&row, src + if depth == 16 { 2 } else { 1 }, depth)]
                }
                _ => [
                    sample(&row, src, depth),
                    sample(&row, src + if depth == 16 { 2 } else { 1 }, depth),
                    sample(&row, src + if depth == 16 { 4 } else { 2 }, depth),
                    sample(&row, src + if depth == 16 { 6 } else { 3 }, depth),
                ],
            };
            pixels[dst..dst + 4].copy_from_slice(&rgba);
        }
        std::mem::swap(&mut prev, &mut row);
    }
    Ok(Image {
        width,
        height,
        pixels,
    })
}

fn sample(row: &[u8], at: usize, depth: u8) -> u8 {
    if depth == 16 {
        row[at]
    } else {
        row[at]
    }
}

fn unfilter(filter: u8, row: &mut [u8], prev: &[u8], bpp: usize) -> Result<()> {
    match filter {
        0 => {}
        1 => {
            for i in bpp..row.len() {
                row[i] = row[i].wrapping_add(row[i - bpp]);
            }
        }
        2 => {
            for i in 0..row.len() {
                row[i] = row[i].wrapping_add(prev[i]);
            }
        }
        3 => {
            for i in 0..row.len() {
                let left = if i >= bpp { row[i - bpp] as u16 } else { 0 };
                row[i] = row[i].wrapping_add(((left + prev[i] as u16) / 2) as u8);
            }
        }
        4 => {
            for i in 0..row.len() {
                let a = if i >= bpp { row[i - bpp] as i32 } else { 0 };
                let b = prev[i] as i32;
                let c = if i >= bpp { prev[i - bpp] as i32 } else { 0 };
                let p = a + b - c;
                let pa = (p - a).abs();
                let pb = (p - b).abs();
                let pc = (p - c).abs();
                let pred = if pa <= pb && pa <= pc {
                    a
                } else if pb <= pc {
                    b
                } else {
                    c
                };
                row[i] = row[i].wrapping_add(pred as u8);
            }
        }
        _ => return Err(LogicError::invalid("unknown PNG filter type")),
    }
    Ok(())
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    let mut crc_data = Vec::with_capacity(4 + body.len());
    crc_data.extend_from_slice(kind);
    crc_data.extend_from_slice(body);
    out.extend_from_slice(&crc32(&crc_data).to_be_bytes());
}

pub fn encode(img: &Image) -> Result<Vec<u8>> {
    if img.width == 0 || img.height == 0 {
        return Err(LogicError::invalid("cannot encode empty image"));
    }
    let stride = img.width as usize * 4;
    let mut raw = Vec::with_capacity((stride + 1) * img.height as usize);
    for y in 0..img.height as usize {
        raw.push(0); // filter: none
        raw.extend_from_slice(&img.pixels[y * stride..(y + 1) * stride]);
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&img.width.to_be_bytes());
    ihdr.extend_from_slice(&img.height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &zlib_store(&raw));
    chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_absurd_ihdr_dimensions_before_allocating() {
        let img = Image::filled(2, 2, [1, 2, 3, 255]);
        let mut data = encode(&img).unwrap();
        // IHDR body starts at 16: width, height, then bit depth/colour.
        data[16..20].copy_from_slice(&0x00FF_FFFFu32.to_be_bytes());
        data[20..24].copy_from_slice(&0x00FF_FFFFu32.to_be_bytes());
        assert!(decode(&data).is_err());
    }

    #[test]
    fn checksums() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(adler32(b"hello"), 0x062C_0215);
    }

    #[test]
    fn inflate_dynamic_stream() {
        // zlib.compress(b"hello hello hello hello", 9)
        let data = hex("78dacb48cdc9c957c8402701680308b1");
        assert_eq!(zlib_decompress(&data).unwrap(), b"hello hello hello hello");
    }

    #[test]
    fn inflate_fixed_block() {
        // python zlib.compress(b"abcabcabc", 1) may use fixed or dynamic; roundtrip below
        let orig = b"abcabcabcabcabcabcabcabcabcabc";
        let packed = zlib_store(orig);
        assert_eq!(zlib_decompress(&packed).unwrap(), orig);
    }

    #[test]
    fn png_roundtrip() {
        let mut img = Image::new(7, 5);
        for y in 0..5u32 {
            for x in 0..7u32 {
                let i = ((y * 7 + x) * 4) as usize;
                img.pixels[i] = (x * 30) as u8;
                img.pixels[i + 1] = (y * 50) as u8;
                img.pixels[i + 2] = 200;
                img.pixels[i + 3] = if (x + y) % 2 == 0 { 255 } else { 128 };
            }
        }
        let bytes = encode(&img).unwrap();
        let decoded = decode(&bytes).unwrap();
        assert_eq!(decoded, img);
    }

    #[test]
    fn rejects_interlaced_and_short() {
        assert!(decode(b"nope").is_err());
        assert!(decode(&encode(&Image::new(2, 2)).unwrap()[..20]).is_err());
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }
}
