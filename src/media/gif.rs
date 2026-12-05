//! GIF87a/89a decode and encode.
//!
//! Decoder: global/local palettes, transparency, interlacing, framed delays and
//! basic disposal compositing. Encoder: per-frame median-cut palette, nearest
//! 15-bit colour lookup, LZW with 12-bit codes, Netscape loop extension.
//!
//! No external tables or crates: the full codec lives here.

use super::png::Image;
use crate::util::{LogicError, Result};
use std::collections::HashMap;

#[derive(Clone, Debug)]
pub struct GifFrame {
    /// Frame delay in centiseconds (GIF's own unit).
    pub delay_cs: u16,
    /// Shared so a video-clip frame lookup does not copy the whole canvas.
    pub image: std::sync::Arc<Image>,
}

pub struct Gif {
    pub width: u32,
    pub height: u32,
    pub frames: Vec<GifFrame>,
}

impl Gif {
    pub fn fps(&self) -> f64 {
        let total: f64 = self
            .frames
            .iter()
            .map(|f| f.delay_cs.max(1) as f64 / 100.0)
            .sum();
        if total <= 0.0 || self.frames.is_empty() {
            10.0
        } else {
            self.frames.len() as f64 / total
        }
    }
}

// ─────────────────────────────── decode ───────────────────────────────

pub fn decode(data: &[u8]) -> Result<Gif> {
    if data.len() < 13 || (&data[..6] != b"GIF87a" && &data[..6] != b"GIF89a") {
        return Err(LogicError::new("E_MEDIA", "not a GIF file"));
    }
    let width = u16::from_le_bytes([data[6], data[7]]) as u32;
    let height = u16::from_le_bytes([data[8], data[9]]) as u32;
    if width == 0 || height == 0 {
        return Err(LogicError::invalid("GIF has an empty logical screen"));
    }
    super::check_canvas(width, height)?;
    let packed = data[10];
    let mut pos = 13;
    let mut global: Option<Vec<[u8; 3]>> = None;
    if packed & 0x80 != 0 {
        let n = 1usize << ((packed & 0x07) as usize + 1);
        global = Some(read_palette(data, &mut pos, n)?);
    }
    let mut canvas = Image::try_new(width, height)?;
    let mut frames = Vec::new();
    let mut gce: Option<(bool, u8, u16, u8)> = None; // transparency, index, delay, disposal
    while pos < data.len() {
        match data[pos] {
            0x3B => break, // trailer
            0x21 => {
                pos += 1;
                let label = *data
                    .get(pos)
                    .ok_or_else(|| LogicError::invalid("truncated GIF extension"))?;
                pos += 1;
                match label {
                    0xF9 => {
                        if pos + 6 > data.len() {
                            return Err(LogicError::invalid("truncated GIF control block"));
                        }
                        let size = data[pos] as usize;
                        if size < 4 {
                            skip_sub_blocks(data, &mut pos)?;
                            continue;
                        }
                        let p = data[pos + 1];
                        let delay = u16::from_le_bytes([data[pos + 2], data[pos + 3]]);
                        let trans = data[pos + 4];
                        gce = Some((
                            p & 0x01 != 0,
                            trans,
                            delay,
                            (p >> 2) & 0x07,
                        ));
                        skip_sub_blocks(data, &mut pos)?;
                    }
                    0xFF => {
                        // Application extension: one size-prefixed block
                        // (e.g. "NETSCAPE2.0") followed by sub-blocks.
                        let n = *data
                            .get(pos)
                            .ok_or_else(|| LogicError::invalid("truncated GIF extension"))?
                            as usize;
                        pos += 1;
                        pos = pos
                            .checked_add(n)
                            .filter(|p| *p <= data.len())
                            .ok_or_else(|| LogicError::invalid("truncated GIF extension"))?;
                        skip_sub_blocks(data, &mut pos)?;
                    }
                    _ => {
                        let n = *data
                            .get(pos)
                            .ok_or_else(|| LogicError::invalid("truncated GIF extension"))?
                            as usize;
                        pos += 1 + n;
                        if pos > data.len() {
                            return Err(LogicError::invalid("truncated GIF extension"));
                        }
                        skip_sub_blocks(data, &mut pos)?;
                    }
                }
            }
            0x2C => {
                pos += 1;
                if pos + 9 > data.len() {
                    return Err(LogicError::invalid("truncated GIF image descriptor"));
                }
                let left = u16::from_le_bytes([data[pos], data[pos + 1]]) as u32;
                let top = u16::from_le_bytes([data[pos + 2], data[pos + 3]]) as u32;
                let fw = u16::from_le_bytes([data[pos + 4], data[pos + 5]]) as u32;
                let fh = u16::from_le_bytes([data[pos + 6], data[pos + 7]]) as u32;
                let ip = data[pos + 8];
                pos += 9;
                if fw == 0 || fh == 0 {
                    return Err(LogicError::invalid("GIF frame has zero size"));
                }
                let local = if ip & 0x80 != 0 {
                    let n = 1usize << ((ip & 0x07) as usize + 1);
                    Some(read_palette(data, &mut pos, n)?)
                } else {
                    None
                };
                let palette = local
                    .as_ref()
                    .or(global.as_ref())
                    .ok_or_else(|| LogicError::invalid("GIF frame has no palette"))?
                    .clone();
                let (transparent, trans_index, delay, disposal) =
                    gce.take().unwrap_or((false, 0, 0, 0));
                let min_code = *data
                    .get(pos)
                    .ok_or_else(|| LogicError::invalid("truncated GIF image data"))?
                    as usize;
                pos += 1;
                let blocks = read_sub_blocks(data, &mut pos)?;
                if min_code < 2 || min_code > 11 {
                    return Err(LogicError::invalid("bad GIF LZW code size"));
                }
                let indices = lzw_decode(&blocks, min_code, (fw * fh) as usize)?;
                if indices.len() < (fw * fh) as usize {
                    return Err(LogicError::invalid("GIF frame data is short"));
                }
                let mut rows: Vec<Vec<u8>> = Vec::with_capacity(fh as usize);
                for y in 0..fh as usize {
                    rows.push(indices[y * fw as usize..(y + 1) * fw as usize].to_vec());
                }
                let order: Vec<usize> = if ip & 0x40 != 0 {
                    deinterlace(fh as usize)
                } else {
                    (0..fh as usize).collect()
                };
                let mut src_row = 0;
                for y in order.into_iter().take(fh as usize) {
                    let row = &rows[y];
                    for x in 0..fw as usize {
                        let idx = row[x] as usize;
                        let px = if transparent && idx == trans_index as usize {
                            [0, 0, 0, 0]
                        } else if idx < palette.len() {
                            [palette[idx][0], palette[idx][1], palette[idx][2], 255]
                        } else {
                            [0, 0, 0, 255]
                        };
                        let dx = left + x as u32;
                        let dy = top + src_row as u32;
                        if dx < width && dy < height {
                            let at = ((dy * width + dx) * 4) as usize;
                            let dst = &mut canvas.pixels[at..at + 4];
                            if px[3] == 255 {
                                dst.copy_from_slice(&px);
                            } else if px[3] == 0 {
                                // transparent pixel leaves the canvas untouched
                            } else {
                                super::blend(dst, px);
                            }
                        }
                    }
                    src_row += 1;
                }
                frames.push(GifFrame {
                    delay_cs: delay.max(1),
                    image: std::sync::Arc::new(canvas.clone()),
                });
                if disposal == 2 {
                    // Restore to background inside the frame rectangle.
                    for y in 0..fh {
                        for x in 0..fw {
                            let dx = left + x;
                            let dy = top + y;
                            if dx < width && dy < height {
                                let at = ((dy * width + dx) * 4) as usize;
                                canvas.pixels[at..at + 4].copy_from_slice(&[0, 0, 0, 0]);
                            }
                        }
                    }
                }
            }
            _ => {
                return Err(LogicError::invalid(format!(
                    "unexpected GIF block 0x{:02x}",
                    data[pos]
                )))
            }
        }
    }
    if frames.is_empty() {
        return Err(LogicError::invalid("GIF has no frames"));
    }
    Ok(Gif {
        width,
        height,
        frames,
    })
}

fn read_palette(data: &[u8], pos: &mut usize, n: usize) -> Result<Vec<[u8; 3]>> {
    let end = pos
        .checked_add(n * 3)
        .filter(|e| *e <= data.len())
        .ok_or_else(|| LogicError::invalid("truncated GIF palette"))?;
    let mut out = Vec::with_capacity(n);
    while *pos < end {
        out.push([data[*pos], data[*pos + 1], data[*pos + 2]]);
        *pos += 3;
    }
    Ok(out)
}

fn skip_sub_blocks(data: &[u8], pos: &mut usize) -> Result<()> {
    loop {
        let n = *data
            .get(*pos)
            .ok_or_else(|| LogicError::invalid("truncated GIF block chain"))?
            as usize;
        *pos += 1;
        if n == 0 {
            return Ok(());
        }
        *pos = pos
            .checked_add(n)
            .filter(|p| *p <= data.len())
            .ok_or_else(|| LogicError::invalid("truncated GIF block chain"))?;
    }
}

fn read_sub_blocks(data: &[u8], pos: &mut usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let n = *data
            .get(*pos)
            .ok_or_else(|| LogicError::invalid("truncated GIF block chain"))?
            as usize;
        *pos += 1;
        if n == 0 {
            return Ok(out);
        }
        let end = pos
            .checked_add(n)
            .filter(|p| *p <= data.len())
            .ok_or_else(|| LogicError::invalid("truncated GIF block chain"))?;
        out.extend_from_slice(&data[*pos..end]);
        *pos = end;
    }
}

fn deinterlace(h: usize) -> Vec<usize> {
    let mut out = Vec::with_capacity(h);
    let mut y = 0;
    while y < h {
        out.push(y);
        y += 8;
    }
    y = 4;
    while y < h {
        out.push(y);
        y += 8;
    }
    y = 2;
    while y < h {
        out.push(y);
        y += 4;
    }
    y = 1;
    while y < h {
        out.push(y);
        y += 2;
    }
    out
}

fn lzw_decode(data: &[u8], min_code: usize, expected: usize) -> Result<Vec<u8>> {
    let clear = 1u16 << min_code;
    let eoi = clear + 1;
    let mut dict: Vec<Vec<u8>> = Vec::with_capacity(4096);
    let reset = |d: &mut Vec<Vec<u8>>| {
        d.clear();
        for i in 0..clear {
            d.push(vec![i as u8]);
        }
        d.push(Vec::new()); // clear
        d.push(Vec::new()); // eoi
    };
    reset(&mut dict);
    let mut size = min_code + 1;
    let mut next = clear + 2;
    let mut bitpos = 0usize;
    let mut prev: Option<u16> = None;
    let mut out = Vec::with_capacity(expected);

    let read_code = |bitpos: &mut usize, size: usize| -> Option<u16> {
        if *bitpos + size > data.len() * 8 {
            return None;
        }
        let mut v = 0u16;
        for i in 0..size {
            let p = *bitpos + i;
            let bit = (data[p / 8] >> (p % 8)) & 1;
            v |= (bit as u16) << i;
        }
        *bitpos += size;
        Some(v)
    };

    while out.len() < expected {
        let Some(code) = read_code(&mut bitpos, size) else {
            break;
        };
        if code == clear {
            reset(&mut dict);
            size = min_code + 1;
            next = clear + 2;
            prev = None;
            continue;
        }
        if code == eoi {
            break;
        }
        let entry: Vec<u8> = if (code as usize) < dict.len() && !dict[code as usize].is_empty() {
            dict[code as usize].clone()
        } else if let Some(p) = prev {
            if (code as usize) == dict.len() {
                let mut v = dict[p as usize].clone();
                let first = v.first().copied().unwrap_or(0);
                v.push(first);
                v
            } else {
                return Err(LogicError::invalid("GIF LZW code out of range"));
            }
        } else {
            return Err(LogicError::invalid("GIF LZW stream starts without a code"));
        };
        out.extend_from_slice(&entry);
        if let Some(p) = prev {
            if next < 4096 {
                let mut add = dict[p as usize].clone();
                if let Some(b) = entry.first() {
                    add.push(*b);
                }
                if next as usize == dict.len() {
                    dict.push(add);
                }
                next += 1;
                if next == (1 << size) && size < 12 {
                    size += 1;
                }
            }
        }
        prev = Some(code);
    }
    Ok(out)
}

// ─────────────────────────────── encode ───────────────────────────────

/// Encode RGBA frames. Delay is derived from `fps`; a 0 fps falls back to 10.
/// Frame delay in hundredths of a second, matching the GIF spec.
pub fn delay_for(fps: f64) -> u16 {
    let fps = if fps > 0.0 { fps } else { 10.0 };
    ((100.0 / fps).round() as u16).max(1)
}

/// GIF89a header: logical screen descriptor and optional loop extension.
pub fn encode_header(w: u32, h: u32, loop_forever: bool) -> Result<Vec<u8>> {
    if w == 0 || h == 0 || w > 65535 || h > 65535 {
        return Err(LogicError::invalid("GIF canvas must be 1..65535 px"));
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"GIF89a");
    out.extend_from_slice(&(w as u16).to_le_bytes());
    out.extend_from_slice(&(h as u16).to_le_bytes());
    // No global table; every frame carries a local palette.
    out.push(0x70); // no GCT, 8-bit colour resolution
    out.push(0); // background index
    out.push(0); // aspect
    if loop_forever {
        out.extend_from_slice(&[0x21, 0xFF, 0x0B]);
        out.extend_from_slice(b"NETSCAPE2.0");
        out.extend_from_slice(&[0x03, 0x01, 0x00, 0x00, 0x00]);
    }
    Ok(out)
}

/// One image block, independent of the other frames. `delay` comes from
/// [`delay_for`]; the caller writes the header first and the trailer last.
pub fn encode_frame(frame: &Image, delay: u16) -> Result<Vec<u8>> {
    if frame.width == 0 || frame.height == 0 {
        return Err(LogicError::invalid("GIF frame must be non-empty"));
    }
    let w = frame.width;
    let h = frame.height;
    let (palette, indices) = quantize(frame);
    let table_bits = {
        let mut exp = 1u8;
        while (1usize << exp) < palette.len() {
            exp += 1;
        }
        exp.clamp(1, 8)
    };
    let table_len = 1usize << table_bits;
    let mut out = Vec::new();
    out.extend_from_slice(&[0x21, 0xF9, 0x04, 0x04]); // disposal 1, no transparency
    out.extend_from_slice(&delay.to_le_bytes());
    out.push(0); // transparent index (unused)
    out.push(0); // block terminator
    out.push(0x2C);
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(w as u16).to_le_bytes());
    out.extend_from_slice(&(h as u16).to_le_bytes());
    out.push(0x80 | (table_bits - 1)); // local table, no interlace
    for i in 0..table_len {
        let c = palette.get(i).copied().unwrap_or([0, 0, 0]);
        out.extend_from_slice(&c);
    }
    let min_code = table_bits.max(2);
    out.push(min_code);
    let packed = lzw_encode(&indices, min_code as usize);
    for chunk in packed.chunks(255) {
        out.push(chunk.len() as u8);
        out.extend_from_slice(chunk);
    }
    out.push(0);
    Ok(out)
}

/// Trailer byte closing a GIF stream.
pub const TRAILER: u8 = 0x3B;

/// Encode RGBA frames. Delay is derived from `fps`; a 0 fps falls back to 10.
#[allow(dead_code)]
pub fn encode(frames: &[Image], fps: f64, loop_forever: bool) -> Result<Vec<u8>> {
    if frames.is_empty() {
        return Err(LogicError::invalid("GIF needs at least one frame"));
    }
    let w = frames[0].width;
    let h = frames[0].height;
    let delay = delay_for(fps);
    let mut out = encode_header(w, h, loop_forever)?;
    for frame in frames {
        if frame.width != w || frame.height != h {
            return Err(LogicError::invalid("all GIF frames must share one canvas size"));
        }
        out.extend_from_slice(&encode_frame(frame, delay)?);
    }
    out.push(TRAILER);
    Ok(out)
}

/// Median-cut palette plus a nearest-colour index per pixel.
fn quantize(frame: &Image) -> (Vec<[u8; 3]>, Vec<u8>) {
    let mut bins: Vec<Bin> = vec![Bin::default(); 32768];
    for px in frame.pixels.chunks_exact(4) {
        let key = (((px[0] >> 3) as usize) << 10)
            | (((px[1] >> 3) as usize) << 5)
            | ((px[2] >> 3) as usize);
        let b = &mut bins[key];
        b.n += 1;
        b.r += px[0] as u64;
        b.g += px[1] as u64;
        b.b += px[2] as u64;
    }
    // Representative colour for each 15-bit cell, used to map pixels back to
    // the palette. Empty cells fall back to the cell midpoint.
    let mut reps = vec![[0u8; 3]; 32768];
    for (key, b) in bins.iter().enumerate() {
        if b.n > 0 {
            reps[key] = [(b.r / b.n) as u8, (b.g / b.n) as u8, (b.b / b.n) as u8];
        } else {
            reps[key] = [
                ((((key >> 10) & 31) as u32) * 255 / 31) as u8,
                ((((key >> 5) & 31) as u32) * 255 / 31) as u8,
                (((key & 31) as u32) * 255 / 31) as u8,
            ];
        }
    }
    let mut boxes: Vec<Box> = Vec::new();
    let all: Vec<Bin> = bins.into_iter().filter(|b| b.n > 0).collect();
    if all.is_empty() {
        return (vec![[0, 0, 0]; 2], vec![0; frame.pixels.len() / 4]);
    }
    boxes.push(Box { bins: all });
    while boxes.len() < 256 {
        let Some((at, _)) = boxes
            .iter()
            .enumerate()
            .filter(|(_, b)| b.len() > 1)
            .max_by_key(|(_, b)| b.range())
        else {
            break;
        };
        let mut b = boxes.remove(at);
        let (left, right) = b.split();
        boxes.push(left);
        boxes.push(right);
    }
    let mut palette: Vec<[u8; 3]> = boxes.iter().map(|b| b.color()).collect();
    if palette.is_empty() {
        palette.push([0, 0, 0]);
    }
    // A GIF table must hold at least two entries.
    while palette.len() < 2 {
        palette.push([0, 0, 0]);
    }
    // 15-bit nearest-colour lookup: quantise once per palette entry key.
    let mut lut = vec![0u8; 32768];
    for key in 0..32768 {
        let r = reps[key][0] as i32;
        let g = reps[key][1] as i32;
        let b = reps[key][2] as i32;
        let mut best = 0usize;
        let mut best_d = i32::MAX;
        for (i, c) in palette.iter().enumerate() {
            let dr = r - c[0] as i32;
            let dg = g - c[1] as i32;
            let db = b - c[2] as i32;
            let d = dr * dr + dg * dg + db * db;
            if d < best_d {
                best_d = d;
                best = i;
            }
        }
        lut[key] = best as u8;
    }
    let mut indices = Vec::with_capacity(frame.pixels.len() / 4);
    for px in frame.pixels.chunks_exact(4) {
        let key = (((px[0] >> 3) as usize) << 10)
            | (((px[1] >> 3) as usize) << 5)
            | ((px[2] >> 3) as usize);
        indices.push(lut[key]);
    }
    (palette, indices)
}

#[derive(Clone, Copy, Default)]
struct Bin {
    n: u64,
    r: u64,
    g: u64,
    b: u64,
}

struct Box {
    bins: Vec<Bin>,
}

impl Box {
    fn len(&self) -> usize {
        self.bins.len()
    }
    fn range(&self) -> u64 {
        let (mut rmin, mut rmax) = (u64::MAX, 0u64);
        let (mut gmin, mut gmax) = (u64::MAX, 0u64);
        let (mut bmin, mut bmax) = (u64::MAX, 0u64);
        for x in &self.bins {
            let (r, g, b) = (x.r / x.n.max(1), x.g / x.n.max(1), x.b / x.n.max(1));
            rmin = rmin.min(r);
            rmax = rmax.max(r);
            gmin = gmin.min(g);
            gmax = gmax.max(g);
            bmin = bmin.min(b);
            bmax = bmax.max(b);
        }
        (rmax - rmin).max(gmax - gmin).max(bmax - bmin)
    }
    fn split(&mut self) -> (Box, Box) {
        // Choose the channel with the widest spread.
        let (mut rmin, mut rmax) = (u64::MAX, 0u64);
        let (mut gmin, mut gmax) = (u64::MAX, 0u64);
        let (mut bmin, mut bmax) = (u64::MAX, 0u64);
        for x in &self.bins {
            let (r, g, b) = (x.r / x.n.max(1), x.g / x.n.max(1), x.b / x.n.max(1));
            rmin = rmin.min(r);
            rmax = rmax.max(r);
            gmin = gmin.min(g);
            gmax = gmax.max(g);
            bmin = bmin.min(b);
            bmax = bmax.max(b);
        }
        let channel = if rmax - rmin >= gmax - gmin && rmax - rmin >= bmax - bmin {
            0
        } else if gmax - gmin >= bmax - bmin {
            1
        } else {
            2
        };
        let key = |x: &Bin| match channel {
            0 => x.r / x.n.max(1),
            1 => x.g / x.n.max(1),
            _ => x.b / x.n.max(1),
        };
        self.bins.sort_by_key(key);
        let total: u64 = self.bins.iter().map(|x| x.n).sum();
        let mut acc = 0u64;
        let mut cut = 1usize;
        for (i, x) in self.bins.iter().enumerate() {
            acc += x.n;
            if acc * 2 >= total && i + 1 < self.bins.len() {
                cut = i + 1;
                break;
            }
        }
        let right = self.bins.split_off(cut);
        (Box { bins: self.bins.clone() }, Box { bins: right })
    }
    fn color(&self) -> [u8; 3] {
        let mut n = 0u64;
        let (mut r, mut g, mut b) = (0u64, 0u64, 0u64);
        for x in &self.bins {
            n += x.n;
            r += x.r;
            g += x.g;
            b += x.b;
        }
        if n == 0 {
            [0, 0, 0]
        } else {
            [(r / n) as u8, (g / n) as u8, (b / n) as u8]
        }
    }
}

fn lzw_encode(indices: &[u8], min_code: usize) -> Vec<u8> {
    let clear = 1u16 << min_code;
    let eoi = clear + 1;
    let mut out = BitWriter::new();
    let mut dict: HashMap<(u16, u16), u16> = HashMap::new();
    let mut next = clear + 2;
    let mut size = min_code + 1;
    let reset = |dict: &mut HashMap<(u16, u16), u16>, next: &mut u16, size: &mut usize| {
        dict.clear();
        *next = clear + 2;
        *size = min_code + 1;
    };
    out.write(clear, size);
    if indices.is_empty() {
        out.write(eoi, size);
        return out.finish();
    }
    let mut prefix = indices[0] as u16;
    for &b in &indices[1..] {
        let key = (prefix, b as u16);
        if let Some(&code) = dict.get(&key) {
            prefix = code;
            continue;
        }
        out.write(prefix, size);
        if next < 4096 {
            dict.insert(key, next);
            next += 1;
            // GIF encoders bump one code later than the decoder's table
            // position: the decoder only learns the new entry from the next
            // code. Writing at the same bit width requires the +1.
            if next == (1 << size) + 1 && size < 12 {
                size += 1;
            }
        } else {
            out.write(clear, size);
            reset(&mut dict, &mut next, &mut size);
        }
        prefix = b as u16;
    }
    out.write(prefix, size);
    out.write(eoi, size);
    out.finish()
}

struct BitWriter {
    out: Vec<u8>,
    acc: u32,
    bits: u32,
}

impl BitWriter {
    fn new() -> BitWriter {
        BitWriter {
            out: Vec::new(),
            acc: 0,
            bits: 0,
        }
    }
    fn write(&mut self, code: u16, size: usize) {
        self.acc |= (code as u32) << self.bits;
        self.bits += size as u32;
        while self.bits >= 8 {
            self.out.push((self.acc & 0xFF) as u8);
            self.acc >>= 8;
            self.bits -= 8;
        }
    }
    fn finish(mut self) -> Vec<u8> {
        if self.bits > 0 {
            self.out.push((self.acc & 0xFF) as u8);
        }
        self.out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(w: u32, h: u32, color: [u8; 4]) -> Image {
        Image::filled(w, h, color)
    }

    #[test]
    fn rejects_absurd_logical_screen() {
        let mut data = Vec::new();
        data.extend_from_slice(b"GIF89a");
        data.extend_from_slice(&0xFFFFu16.to_le_bytes());
        data.extend_from_slice(&0xFFFFu16.to_le_bytes());
        data.extend_from_slice(&[0x70, 0, 0]);
        assert!(decode(&data).is_err());
    }

    #[test]
    fn roundtrip_solid_frames() {
        let frames = vec![
            frame(8, 6, [255, 0, 0, 255]),
            frame(8, 6, [0, 128, 255, 255]),
        ];
        let data = encode(&frames, 5.0, true).unwrap();
        assert_eq!(&data[..6], b"GIF89a");
        let gif = decode(&data).unwrap();
        assert_eq!(gif.width, 8);
        assert_eq!(gif.height, 6);
        assert_eq!(gif.frames.len(), 2);
        assert_eq!(gif.frames[0].image.pixel(4, 3), [255, 0, 0, 255]);
        assert_eq!(gif.frames[1].image.pixel(4, 3), [0, 128, 255, 255]);
        assert_eq!(gif.frames[0].delay_cs, 20);
        assert!((gif.fps() - 5.0).abs() < 0.01);
    }

    #[test]
    fn roundtrip_gradient_is_approximate() {
        let mut img = Image::new(16, 16);
        for y in 0..16 {
            for x in 0..16 {
                let at = ((y * 16 + x) * 4) as usize;
                img.pixels[at] = (x * 16) as u8;
                img.pixels[at + 1] = (y * 16) as u8;
                img.pixels[at + 2] = 128;
                img.pixels[at + 3] = 255;
            }
        }
        let data = encode(&[img], 10.0, false).unwrap();
        let gif = decode(&data).unwrap();
        let px = gif.frames[0].image.pixel(8, 8);
        assert!(px[0].abs_diff(128) < 24, "red {}", px[0]);
        assert!(px[1].abs_diff(128) < 24, "green {}", px[1]);
    }

    #[test]
    fn lzw_roundtrip_debug() {
        for n in [1usize, 2, 5, 48, 300] {
            let indices: Vec<u8> = (0..n).map(|i| (i % 2) as u8).collect();
            let packed = lzw_encode(&indices, 2);
            let back = lzw_decode(&packed, 2, n).unwrap();
            assert_eq!(back.len(), n, "n={} packed={}", n, packed.len());
            assert_eq!(back, indices, "n={}", n);
        }
        for n in [1usize, 2, 5, 48, 300] {
            let indices: Vec<u8> = (0..n).map(|i| (i * 7 % 5) as u8).collect();
            let packed = lzw_encode(&indices, 3);
            let back = lzw_decode(&packed, 3, n).unwrap();
            assert_eq!(back.len(), n, "min3 n={}", n);
            assert_eq!(back, indices, "min3 n={}", n);
        }
    }

    #[test]
    fn decodes_external_gif() {
        let Ok(path) = std::env::var("LE_GIF_PATH") else { return };
        let data = std::fs::read(path).unwrap();
        let g = decode(&data).unwrap();
        eprintln!("EXT {}x{} frames={} px={:?}", g.width, g.height, g.frames.len(), g.frames[0].image.pixel(2, 2));
        assert!(g.frames.len() > 1);
    }

    #[test]
    fn rejects_junk() {
        assert!(decode(b"GIF89a").is_err());
        assert!(decode(b"not a gif").is_err());
        assert!(encode(&[], 10.0, true).is_err());
    }
}
