//! Baseline and progressive JPEG (ITU-T T.81) decoder — grayscale and
//! YCbCr/RGB colour, any chroma sampling (4:4:4, 4:2:2, 4:2:0, 4:1:1), restart
//! markers, and progressive scans.
//!
//! Everything is implemented here: marker parsing, canonical Huffman tables,
//! zigzag/quantisation, a separable 8x8 inverse DCT and chroma upsampling. No
//! external crates or tables. Arithmetic-coded and 12-bit streams are reported
//! as unsupported rather than mis-decoded.

use super::png::Image;
use crate::util::{LogicError, Result};
use std::collections::HashMap;
use std::sync::OnceLock;

const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27,
    20, 13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58,
    59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

const MAX_PIXELS: usize = 100_000_000;

pub fn sniff(data: &[u8]) -> bool {
    data.len() >= 3 && data[0] == 0xFF && data[1] == 0xD8 && data[2] == 0xFF
}

// ────────────────────────────── entropy bits ──────────────────────────────

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    cur: u32,
    n: u32,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Bits<'a> {
        Bits {
            data,
            pos: 0,
            cur: 0,
            n: 0,
        }
    }

    fn bit(&mut self) -> Result<u32> {
        if self.n == 0 {
            let b = *self
                .data
                .get(self.pos)
                .ok_or_else(|| LogicError::invalid("JPEG entropy data ended early"))?;
            self.pos += 1;
            self.cur = b as u32;
            self.n = 8;
        }
        self.n -= 1;
        Ok((self.cur >> self.n) & 1)
    }

    fn bits(&mut self, n: u32) -> Result<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Ok(v)
    }

    fn exhausted(&self) -> bool {
        self.n == 0 && self.pos >= self.data.len()
    }
}

fn extend(v: u32, s: u32) -> i32 {
    if s == 0 {
        0
    } else if v < (1u32 << (s - 1)) {
        v as i32 - (1i32 << s) + 1
    } else {
        v as i32
    }
}

// ────────────────────────────── huffman ──────────────────────────────

struct Huff {
    tables: Vec<HashMap<u32, u8>>,
}

impl Huff {
    fn build(counts: &[u8], vals: &[u8]) -> Result<Huff> {
        let mut tables: Vec<HashMap<u32, u8>> = vec![HashMap::new(); 17];
        let mut code = 0u32;
        let mut k = 0usize;
        for len in 1..=16usize {
            for _ in 0..counts[len - 1] {
                let v = *vals
                    .get(k)
                    .ok_or_else(|| LogicError::invalid("JPEG Huffman table is malformed"))?;
                tables[len].insert(code, v);
                k += 1;
                code += 1;
            }
            code <<= 1;
        }
        Ok(Huff { tables })
    }

    fn decode(&self, br: &mut Bits) -> Result<u8> {
        let mut code = 0u32;
        for len in 1..=16usize {
            code = (code << 1) | br.bit()?;
            if let Some(&v) = self.tables[len].get(&code) {
                return Ok(v);
            }
        }
        Err(LogicError::invalid("JPEG Huffman code is invalid"))
    }
}

type Quant = [u16; 64];

struct Component {
    id: u8,
    hs: usize,
    vs: usize,
    tq: usize,
    bw: usize,
    bh: usize,
    aw: usize,
    ah: usize,
    coeffs: Vec<[i32; 64]>,
    pred: i32,
}

impl Component {
    fn block(&self, bx: usize, by: usize) -> &[i32; 64] {
        &self.coeffs[by * self.aw + bx]
    }
    fn block_mut(&mut self, bx: usize, by: usize) -> &mut [i32; 64] {
        &mut self.coeffs[by * self.aw + bx]
    }
}

struct Frame {
    w: usize,
    h: usize,
    hmax: usize,
    vmax: usize,
    mcu_cols: usize,
    mcu_rows: usize,
    progressive: bool,
    comps: Vec<Component>,
}

pub fn decode(data: &[u8]) -> Result<Image> {
    if !sniff(data) {
        return Err(LogicError::new("E_MEDIA", "not a JPEG file"));
    }
    let mut pos = 2usize;
    let mut quant: [Option<Quant>; 4] = [None, None, None, None];
    let mut dc_tables: [Option<Huff>; 4] = [None, None, None, None];
    let mut ac_tables: [Option<Huff>; 4] = [None, None, None, None];
    let mut frame: Option<Frame> = None;
    let mut adobe_transform: Option<u8> = None;
    let mut restart_interval = 0usize;

    while pos + 1 < data.len() {
        if data[pos] != 0xFF {
            pos += 1;
            continue;
        }
        let mut m = data[pos + 1];
        while m == 0xFF && pos + 2 < data.len() {
            pos += 1;
            m = data[pos + 1];
        }
        pos += 2;
        match m {
            0xD8 | 0xD9 | 0x01 => {}
            0xD0..=0xD7 => {}
            0xDD => {
                let len = read_len(data, pos)?;
                if len < 4 || pos + len > data.len() {
                    return Err(LogicError::invalid("short JPEG DRI"));
                }
                restart_interval =
                    u16::from_be_bytes([data[pos + 2], data[pos + 3]]) as usize;
                pos += len;
            }
            0xC0 | 0xC1 | 0xC2 => {
                let len = read_len(data, pos)?;
                if len < 8 + 3 || pos + len > data.len() {
                    return Err(LogicError::invalid("short JPEG SOF"));
                }
                let precision = data[pos + 2];
                if precision != 8 {
                    return Err(LogicError::new(
                        "E_MEDIA",
                        format!("{} bit JPEG samples are not supported", precision),
                    ));
                }
                let h = u16::from_be_bytes([data[pos + 3], data[pos + 4]]) as usize;
                let w = u16::from_be_bytes([data[pos + 5], data[pos + 6]]) as usize;
                let nc = data[pos + 7] as usize;
                if w == 0 || h == 0 || nc == 0 || nc > 4 || len < 8 + nc * 3 {
                    return Err(LogicError::invalid("bad JPEG frame header"));
                }
                if w * h > MAX_PIXELS {
                    return Err(LogicError::new("E_MEDIA", "JPEG is too large to decode"));
                }
                let mut describe = Vec::with_capacity(nc);
                let mut hmax = 1usize;
                let mut vmax = 1usize;
                for c in 0..nc {
                    let base = pos + 8 + c * 3;
                    let id = data[base];
                    let s = data[base + 1];
                    let hs = (s >> 4) as usize;
                    let vs = (s & 15) as usize;
                    let tq = data[base + 2] as usize;
                    if hs == 0 || vs == 0 || hs > 4 || vs > 4 || tq > 3 {
                        return Err(LogicError::invalid("bad JPEG component"));
                    }
                    hmax = hmax.max(hs);
                    vmax = vmax.max(vs);
                    describe.push((id, hs, vs, tq));
                }
                let mcu_cols = (w + 8 * hmax - 1) / (8 * hmax);
                let mcu_rows = (h + 8 * vmax - 1) / (8 * vmax);
                let mut comps = Vec::with_capacity(nc);
                for (id, hs, vs, tq) in describe {
                    let aw = mcu_cols * hs;
                    let ah = mcu_rows * vs;
                    let bw = (w * hs + 8 * hmax - 1) / (8 * hmax);
                    let bh = (h * vs + 8 * vmax - 1) / (8 * vmax);
                    comps.push(Component {
                        id,
                        hs,
                        vs,
                        tq,
                        bw,
                        bh,
                        aw,
                        ah,
                        coeffs: vec![[0i32; 64]; aw * ah],
                        pred: 0,
                    });
                }
                frame = Some(Frame {
                    w,
                    h,
                    hmax,
                    vmax,
                    mcu_cols,
                    mcu_rows,
                    progressive: m == 0xC2,
                    comps,
                });
                pos += len;
            }
            0xC4 => {
                let len = read_len(data, pos)?;
                let mut p = pos + 2;
                let end = pos + len;
                if end > data.len() {
                    return Err(LogicError::invalid("short JPEG DHT"));
                }
                while p < end {
                    let tc_th = data[p];
                    let class = tc_th >> 4;
                    let id = (tc_th & 15) as usize;
                    if id > 3 || class > 1 || p + 17 > end {
                        return Err(LogicError::invalid("bad JPEG Huffman table"));
                    }
                    let mut counts = [0u8; 16];
                    counts.copy_from_slice(&data[p + 1..p + 17]);
                    let total: usize = counts.iter().map(|c| *c as usize).sum();
                    if p + 17 + total > end {
                        return Err(LogicError::invalid("bad JPEG Huffman table length"));
                    }
                    let table = Huff::build(&counts, &data[p + 17..p + 17 + total])?;
                    if class == 0 {
                        dc_tables[id] = Some(table);
                    } else {
                        ac_tables[id] = Some(table);
                    }
                    p += 17 + total;
                }
                pos += len;
            }
            0xDB => {
                let len = read_len(data, pos)?;
                let mut p = pos + 2;
                let end = pos + len;
                if end > data.len() {
                    return Err(LogicError::invalid("short JPEG DQT"));
                }
                while p < end {
                    let pq_tq = data[p];
                    let precision = pq_tq >> 4;
                    let id = (pq_tq & 15) as usize;
                    if id > 3 || precision > 1 {
                        return Err(LogicError::invalid("bad JPEG quantisation table"));
                    }
                    p += 1;
                    let mut q = [0u16; 64];
                    for z in 0..64 {
                        q[z] = if precision == 1 {
                            if p + 2 > end {
                                return Err(LogicError::invalid("short JPEG DQT body"));
                            }
                            let v = u16::from_be_bytes([data[p], data[p + 1]]);
                            p += 2;
                            v
                        } else {
                            if p + 1 > end {
                                return Err(LogicError::invalid("short JPEG DQT body"));
                            }
                            let v = data[p] as u16;
                            p += 1;
                            v
                        };
                    }
                    quant[id] = Some(q);
                }
                pos += len;
            }
            0xEE => {
                // APP14 Adobe marker carries the colour transform.
                if pos + 14 <= data.len() && &data[pos + 2..pos + 7] == b"Adobe" {
                    adobe_transform = Some(data[pos + 13]);
                }
                let len = read_len(data, pos)?;
                pos += len;
            }
            0xDA => {
                let len = read_len(data, pos)?;
                if pos + len > data.len() || len < 6 {
                    return Err(LogicError::invalid("short JPEG SOS"));
                }
                let ns = data[pos + 2] as usize;
                if ns == 0 || ns > 4 || len < 6 + ns * 2 {
                    return Err(LogicError::invalid("bad JPEG scan header"));
                }
                let mut order: Vec<(usize, usize, usize)> = Vec::with_capacity(ns);
                for i in 0..ns {
                    let cs = data[pos + 3 + i * 2];
                    let sel = data[pos + 4 + i * 2];
                    let ci = frame
                        .as_ref()
                        .and_then(|f| f.comps.iter().position(|c| c.id == cs))
                        .ok_or_else(|| {
                            LogicError::invalid("JPEG scan names an unknown component")
                        })?;
                    order.push((ci, (sel >> 4) as usize, (sel & 15) as usize));
                }
                let ss = data[pos + 3 + ns * 2] as usize;
                let se = data[pos + 4 + ns * 2] as usize;
                let ahal = data[pos + 5 + ns * 2];
                let ah = (ahal >> 4) as u32;
                let al = (ahal & 15) as u32;
                let entropy_start = pos + len;

                let (segments, next_pos) = entropy_segments(data, entropy_start);
                let f = frame
                    .as_mut()
                    .ok_or_else(|| LogicError::invalid("JPEG scan before frame header"))?;
                if f.progressive {
                    decode_scan_progressive(
                        f, &order, ss, se, ah, al, &segments, &dc_tables, &ac_tables, &quant,
                    )?;
                } else {
                    decode_scan_sequential(
                        f,
                        &order,
                        &segments,
                        restart_interval,
                        &dc_tables,
                        &ac_tables,
                    )?;
                }
                pos = next_pos;
            }
            0xC3 | 0xC5..=0xC7 | 0xC9..=0xCF => {
                return Err(LogicError::new(
                    "E_MEDIA",
                    "this JPEG uses arithmetic or lossless coding, which is not supported",
                ))
            }
            _ => {
                let len = read_len(data, pos)?;
                if len < 2 {
                    break;
                }
                pos += len;
            }
        }
    }

    let f = frame.ok_or_else(|| LogicError::new("E_MEDIA", "JPEG has no frame header"))?;
    reconstruct(&f, &quant, adobe_transform)
}

fn read_len(data: &[u8], pos: usize) -> Result<usize> {
    if pos + 1 >= data.len() {
        return Err(LogicError::invalid("truncated JPEG marker"));
    }
    Ok(u16::from_be_bytes([data[pos], data[pos + 1]]) as usize)
}

/// Split entropy-coded data at restart markers and unstuff 0xFF00 -> 0xFF.
fn entropy_segments(data: &[u8], start: usize) -> (Vec<Vec<u8>>, usize) {
    let mut segments: Vec<Vec<u8>> = vec![Vec::new()];
    let mut i = start;
    while i < data.len() {
        let b = data[i];
        if b != 0xFF {
            segments.last_mut().unwrap().push(b);
            i += 1;
            continue;
        }
        let n = match data.get(i + 1) {
            Some(v) => *v,
            None => break,
        };
        if n == 0x00 {
            segments.last_mut().unwrap().push(0xFF);
            i += 2;
        } else if (0xD0..=0xD7).contains(&n) {
            segments.push(Vec::new());
            i += 2;
        } else {
            return (segments, i);
        }
    }
    (segments, data.len())
}

fn decode_scan_sequential(
    f: &mut Frame,
    order: &[(usize, usize, usize)],
    segments: &[Vec<u8>],
    restart_interval: usize,
    dc: &[Option<Huff>; 4],
    ac: &[Option<Huff>; 4],
) -> Result<()> {
    let interleaved = order.len() > 1;
    let total = if interleaved {
        f.mcu_cols * f.mcu_rows
    } else {
        let (ci, _, _) = order[0];
        f.comps[ci].bw * f.comps[ci].bh
    };
    let mut seg = 0usize;
    let mut bits = Bits::new(&segments[0]);
    let mut mcu = 0usize;
    loop {
        if mcu >= total {
            break;
        }
        if bits.exhausted() {
            if seg + 1 < segments.len() {
                seg += 1;
                bits = Bits::new(&segments[seg]);
                for &(ci, _, _) in order {
                    f.comps[ci].pred = 0;
                }
            } else {
                break;
            }
        }
        let _ = restart_interval;
        if interleaved {
            let mx = mcu % f.mcu_cols;
            let my = mcu / f.mcu_cols;
            for &(ci, dcs, acs) in order {
                let (hs, vs) = (f.comps[ci].hs, f.comps[ci].vs);
                for j in 0..vs {
                    for i in 0..hs {
                        decode_block(f, ci, mx * hs + i, my * vs + j, dcs, acs, dc, ac, &mut bits)?;
                    }
                }
            }
        } else {
            let (ci, dcs, acs) = order[0];
            let bw = f.comps[ci].bw;
            decode_block(f, ci, mcu % bw, mcu / bw, dcs, acs, dc, ac, &mut bits)?;
        }
        mcu += 1;
    }
    Ok(())
}

fn decode_block(
    f: &mut Frame,
    ci: usize,
    bx: usize,
    by: usize,
    dcs: usize,
    acs: usize,
    dc: &[Option<Huff>; 4],
    ac: &[Option<Huff>; 4],
    br: &mut Bits,
) -> Result<()> {
    let comp = &mut f.comps[ci];
    let dct = dc[dcs]
        .as_ref()
        .ok_or_else(|| LogicError::invalid("JPEG uses a missing DC table"))?;
    let act = ac[acs]
        .as_ref()
        .ok_or_else(|| LogicError::invalid("JPEG uses a missing AC table"))?;
    let s = dct.decode(br)?;
    let diff = extend(br.bits(s as u32)?, s as u32);
    comp.pred += diff;
    let mut block = [0i32; 64];
    block[0] = comp.pred;
    let mut k = 1usize;
    while k < 64 {
        let rs = act.decode(br)?;
        let r = (rs >> 4) as usize;
        let sz = (rs & 15) as u32;
        if sz == 0 {
            if r == 15 {
                k += 16;
                continue;
            }
            break;
        }
        k += r;
        if k >= 64 {
            break;
        }
        let v = extend(br.bits(sz)?, sz);
        block[ZIGZAG[k]] = v;
        k += 1;
    }
    *comp.block_mut(bx, by) = block;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn decode_scan_progressive(
    f: &mut Frame,
    order: &[(usize, usize, usize)],
    ss: usize,
    se: usize,
    ah: u32,
    al: u32,
    segments: &[Vec<u8>],
    dc: &[Option<Huff>; 4],
    ac: &[Option<Huff>; 4],
    _quant: &[Option<Quant>; 4],
) -> Result<()> {
    let interleaved = order.len() > 1;
    let total = if interleaved {
        f.mcu_cols * f.mcu_rows
    } else {
        let (ci, _, _) = order[0];
        f.comps[ci].bw * f.comps[ci].bh
    };
    let mut seg = 0usize;
    let mut bits = Bits::new(&segments[0]);
    let mut eobrun = 0u32;
    let mut mcu = 0usize;
    // DC predictors are reset at the start of every scan (F.2.2.1).
    for &(ci, _, _) in order {
        f.comps[ci].pred = 0;
    }
    loop {
        if mcu >= total {
            break;
        }
        if bits.exhausted() {
            if seg + 1 < segments.len() {
                seg += 1;
                bits = Bits::new(&segments[seg]);
                eobrun = 0;
                for &(ci, _, _) in order {
                    f.comps[ci].pred = 0;
                }
            } else {
                break;
            }
        }
        if interleaved {
            let mx = mcu % f.mcu_cols;
            let my = mcu / f.mcu_cols;
            for &(ci, dcs, acs) in order {
                let (hs, vs) = (f.comps[ci].hs, f.comps[ci].vs);
                for j in 0..vs {
                    for i in 0..hs {
                        pblock(
                            f, ci, mx * hs + i, my * vs + j, ss, se, ah, al, dcs, acs, dc, ac,
                            &mut bits, &mut eobrun,
                        )?;
                    }
                }
            }
        } else {
            let (ci, dcs, acs) = order[0];
            let bw = f.comps[ci].bw;
            pblock(
                f, ci, mcu % bw, mcu / bw, ss, se, ah, al, dcs, acs, dc, ac, &mut bits, &mut eobrun,
            )?;
        }
        mcu += 1;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn pblock(
    f: &mut Frame,
    ci: usize,
    bx: usize,
    by: usize,
    ss: usize,
    se: usize,
    ah: u32,
    al: u32,
    dcs: usize,
    acs: usize,
    dc: &[Option<Huff>; 4],
    ac: &[Option<Huff>; 4],
    br: &mut Bits,
    eobrun: &mut u32,
) -> Result<()> {
    let comp = &mut f.comps[ci];
    if ss == 0 {
        if ah == 0 {
            let dct = dc[dcs]
                .as_ref()
                .ok_or_else(|| LogicError::invalid("missing JPEG DC table"))?;
            let s = dct.decode(br)?;
            let diff = extend(br.bits(s as u32)?, s as u32);
            comp.pred += diff;
            comp.block_mut(bx, by)[0] = comp.pred << al;
        } else {
            let bit = br.bit()? as i32;
            comp.block_mut(bx, by)[0] |= bit << al;
        }
        return Ok(());
    }
    let act = ac[acs]
        .as_ref()
        .ok_or_else(|| LogicError::invalid("missing JPEG AC table"))?;
    if ah == 0 {
        if *eobrun > 0 {
            *eobrun -= 1;
            return Ok(());
        }
        let block = comp.block_mut(bx, by);
        let mut k = ss;
        while k <= se {
            let rs = act.decode(br)?;
            let r = (rs >> 4) as usize;
            let s = (rs & 15) as u32;
            if s == 0 {
                if r == 15 {
                    k += 16;
                    continue;
                }
                // EOBr: the run includes the current block, which is done now.
                *eobrun = (1u32 << r) + br.bits(r as u32)? - 1;
                break;
            }
            k += r;
            if k > se {
                break;
            }
            let v = extend(br.bits(s)?, s) << al;
            block[ZIGZAG[k]] = v;
            k += 1;
        }
        return Ok(());
    }
    // AC refinement (Ah > 0).
    let p1 = 1i32 << al;
    let block = comp.block_mut(bx, by);
    let mut k = ss;
    if *eobrun == 0 {
        while k <= se {
            let rs = act.decode(br)?;
            let r0 = (rs >> 4) as usize;
            let s = (rs & 15) as u32;
            if s == 0 {
                if r0 < 15 {
                    *eobrun = (1u32 << r0) + br.bits(r0 as u32)?;
                    break;
                }
            } else if s != 1 {
                return Err(LogicError::invalid("bad progressive AC refinement"));
            }
            let (mut r, new) = if s == 0 {
                (r0, 0i32)
            } else {
                let bit = br.bit()?;
                (r0, if bit == 1 { p1 } else { -p1 })
            };
            loop {
                if k > se {
                    break;
                }
                let idx = ZIGZAG[k];
                if block[idx] != 0 {
                    let bit = br.bit()?;
                    if bit == 1 && (block[idx] & p1) == 0 {
                        block[idx] += if block[idx] > 0 { p1 } else { -p1 };
                    }
                } else if r == 0 {
                    break;
                } else {
                    r -= 1;
                }
                k += 1;
            }
            if new != 0 && k <= se {
                block[ZIGZAG[k]] = new;
            }
            // The encoder's loop advances past the coefficient where it stopped,
            // whether a new value was placed there or not (ZRL skips it).
            k += 1;
        }
    }
    if *eobrun > 0 {
        while k <= se {
            let idx = ZIGZAG[k];
            if block[idx] != 0 {
                let bit = br.bit()?;
                if bit == 1 && (block[idx] & p1) == 0 {
                    block[idx] += if block[idx] > 0 { p1 } else { -p1 };
                }
            }
            k += 1;
        }
        *eobrun -= 1;
    }
    Ok(())
}

// ────────────────────────────── reconstruction ──────────────────────────────

fn reconstruct(f: &Frame, quant: &[Option<Quant>; 4], adobe: Option<u8>) -> Result<Image> {
    let nc = f.comps.len();
    if nc != 1 && nc != 3 {
        return Err(LogicError::new(
            "E_MEDIA",
            "only grayscale and YCbCr/RGB JPEGs are supported",
        ));
    }
    let mut planes: Vec<Vec<u8>> = Vec::with_capacity(nc);
    for comp in &f.comps {
        let q = quant[comp.tq]
            .ok_or_else(|| LogicError::invalid("JPEG references a missing quant table"))?;
        let pw = comp.aw * 8;
        let ph = comp.ah * 8;
        let mut plane = vec![0u8; pw * ph];
        for by in 0..comp.ah {
            for bx in 0..comp.aw {
                let coeff = comp.block(bx, by);
                let mut deq = [0i32; 64];
                for z in 0..64 {
                    deq[ZIGZAG[z]] = coeff[ZIGZAG[z]] * q[z] as i32;
                }
                let mut out = [0u8; 64];
                idct(&deq, &mut out);
                for y in 0..8 {
                    for x in 0..8 {
                        plane[(by * 8 + y) * pw + bx * 8 + x] = out[y * 8 + x];
                    }
                }
            }
        }
        planes.push(plane);
    }

    let direct_rgb = nc == 3 && (adobe == Some(0) || is_rgb_ids(&f.comps));
    let mut img = Image::new(f.w as u32, f.h as u32);
    for y in 0..f.h {
        for x in 0..f.w {
            let px = if nc == 1 {
                let v = sample(&planes[0], &f.comps[0], f.hmax, f.vmax, x, y);
                [v, v, v, 255]
            } else if direct_rgb {
                [
                    sample(&planes[0], &f.comps[0], f.hmax, f.vmax, x, y),
                    sample(&planes[1], &f.comps[1], f.hmax, f.vmax, x, y),
                    sample(&planes[2], &f.comps[2], f.hmax, f.vmax, x, y),
                    255,
                ]
            } else {
                let yy = sample(&planes[0], &f.comps[0], f.hmax, f.vmax, x, y) as f32;
                let cb = sample(&planes[1], &f.comps[1], f.hmax, f.vmax, x, y) as f32 - 128.0;
                let cr = sample(&planes[2], &f.comps[2], f.hmax, f.vmax, x, y) as f32 - 128.0;
                [
                    clamp_u8(yy + 1.402 * cr),
                    clamp_u8(yy - 0.344_136 * cb - 0.714_136 * cr),
                    clamp_u8(yy + 1.772 * cb),
                    255,
                ]
            };
            let at = ((y * f.w + x) * 4) as usize;
            img.pixels[at..at + 4].copy_from_slice(&px);
        }
    }
    Ok(img)
}

fn is_rgb_ids(comps: &[Component]) -> bool {
    comps.len() == 3 && comps[0].id == b'R' && comps[1].id == b'G' && comps[2].id == b'B'
}

fn sample(plane: &[u8], comp: &Component, hmax: usize, vmax: usize, x: usize, y: usize) -> u8 {
    let pw = comp.aw * 8;
    let ph = comp.ah * 8;
    let sx = (x * comp.hs / hmax).min(pw - 1);
    let sy = (y * comp.vs / vmax).min(ph - 1);
    plane.get(sy * pw + sx).copied().unwrap_or(0)
}

fn clamp_u8(v: f32) -> u8 {
    if v <= 0.0 {
        0
    } else if v >= 255.0 {
        255
    } else {
        (v + 0.5) as u8
    }
}

fn cos_table() -> &'static [[f64; 8]; 8] {
    static T: OnceLock<[[f64; 8]; 8]> = OnceLock::new();
    T.get_or_init(|| {
        let mut t = [[0f64; 8]; 8];
        for x in 0..8 {
            for u in 0..8 {
                t[x][u] = (((2 * x + 1) as f64) * u as f64 * std::f64::consts::PI / 16.0).cos();
            }
        }
        t
    })
}

fn c(u: usize) -> f64 {
    if u == 0 {
        1.0 / std::f64::consts::SQRT_2
    } else {
        1.0
    }
}

/// Separable inverse DCT. `block` is dequantised (natural order); output is the
/// 8x8 spatial block in raster order.
fn idct(block: &[i32; 64], out: &mut [u8; 64]) {
    let cos = cos_table();
    let mut tmp = [0f64; 64];
    for u in 0..8 {
        for y in 0..8 {
            let mut s = 0f64;
            for v in 0..8 {
                s += c(v) * block[u * 8 + v] as f64 * cos[y][v];
            }
            tmp[u * 8 + y] = s * 0.5;
        }
    }
    for x in 0..8 {
        for y in 0..8 {
            let mut s = 0f64;
            for u in 0..8 {
                s += c(u) * tmp[u * 8 + y] * cos[x][u];
            }
            out[x * 8 + y] = clamp_u8((s * 0.5 + 128.0) as f32);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(s: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let mut val = 0u32;
        let mut bits = 0u32;
        for ch in s.bytes() {
            let d = match ch {
                b'A'..=b'Z' => ch - b'A',
                b'a'..=b'z' => ch - b'a' + 26,
                b'0'..=b'9' => ch - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => continue,
            } as u32;
            val = (val << 6) | d;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((val >> bits) as u8);
            }
        }
        out
    }

    #[test]
    fn decodes_solid_red_444() {
        let data = b64("/9j/4AAQSkZJRgABAgAAAQABAAD//gAQTGF2YzYzLjI0LjEwMAD/2wBDAAgGBgcGBwgICAgICAkJCQoKCgkJCQkKCgoKCgoMDAwKCgoKCgoKDAwMDA0ODQ0NDA0ODg8PDxISEREVFRUZGR//xABNAAEBAAAAAAAAAAAAAAAAAAAABgEBAQEAAAAAAAAAAAAAAAAAAAYHEAEAAAAAAAAAAAAAAAAAAAAAEQEAAAAAAAAAAAAAAAAAAAAA/8AAEQgAEAAQAwESAAISAAMSAP/aAAwDAQACEQMRAD8AixJjfwAB/9k=");
        let img = decode(&data).unwrap();
        assert_eq!(img.width, 16);
        assert_eq!(img.height, 16);
        let p = img.pixel(8, 8);
        assert!(p[0] > 250 && p[1] < 5 && p[2] < 5, "got {:?}", p);
    }

    #[test]
    fn decodes_colour_420() {
        let data = b64("/9j/4AAQSkZJRgABAgAAAQABAAD//gAQTGF2YzYzLjI0LjEwMAD/2wBDAAgICAkICQsLCwsLCw0MDQ0NDQ0NDQ0NDQ0ODg4REREODg4NDQ4OEBARERITEhERERETExQUFBgYFxccHB0iIin/xABsAAEBAQAAAAAAAAAAAAAAAAAGAwUBAQEAAAAAAAAAAAAAAAAAAAECEAACAgEEAgIDAQAAAAAAAAADAgEEEQYSBRMAISJBQiMxFREAAQQCAgEFAQAAAAAAAAAAAQIRBBIDBSQUEwBBMiMVIf/AABEIABAAEAMBIgACEQADEQD/2gAMAwEAAhEDEQA/ADM1LOntNUiCO4rFkI7MlAV0mEPIyCVWiEZZgRsPEflLRmYx425zmE0bygbFUAhVkKPvAEI4hgt1KTrVZFEEhSOw/kq9mN2Yz5lWxUOY09x6/wCjWDAK1aq7bxvEdIxDh2/am3fIZ+Mz6mcZnHkdW1eQ1HesVUo2hbMYZRENv9JPpYRPoef7PqfJkV2Y1StWw6xn/oNxSs8drDL4zIqBk+F6g+z+jERk2ESDLYyUdwZU5WoTXYCE+VX0rKUmF4WUSmmMhqfz/9k=");
        let img = decode(&data).unwrap();
        assert_eq!(img.width, 16);
        assert_eq!(img.height, 16);
        let mut min = 255u8;
        let mut max = 0u8;
        for px in img.pixels.chunks_exact(4) {
            min = min.min(px[0]);
            max = max.max(px[0]);
        }
        assert!(max - min > 40, "expected colour variation, min={} max={}", min, max);
    }

    #[test]
    fn decodes_progressive_multi_scan() {
        // 16x16 RGB gradient saved as progressive 4:4:4 (Pillow, quality 80).
        // Exercises DC first/refine, AC first/refine and EOB runs across scans.
        let data = b64("/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAYEBQYFBAYGBQYHBwYIChAKCgkJChQODwwQFxQYGBcUFhYaHSUfGhsjHBYWICwgIyYnKSopGR8tMC0oMCUoKSj/2wBDAQcHBwoIChMKChMoGhYaKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCj/wgARCAAQABADAREAAhEBAxEB/8QAFQABAQAAAAAAAAAAAAAAAAAABQb/xAAXAQADAQAAAAAAAAAAAAAAAAABAgYH/9oADAMBAAIQAxAAAAGPYPPRNrnboov/xAAXEAADAQAAAAAAAAAAAAAAAAAAAwQR/9oACAEBAAEFAkzCZhMwqfD/xAAWEQEBAQAAAAAAAAAAAAAAAAAEABH/2gAIAQMBAT8BMqMqMqKnb//EABkRAAMBAQEAAAAAAAAAAAAAAAABAwIREv/aAAgBAgEBPwFCEUtiOfVHxH//xAAWEAADAAAAAAAAAAAAAAAAAAAAECH/2gAIAQEABj8CdP/EABgQAAMBAQAAAAAAAAAAAAAAAAAhMQER/9oACAEBAAE/IYoiiKMcdQ//2gAMAwEAAgADAAAAEL4f/8QAFxEAAwEAAAAAAAAAAAAAAAAAAAEhMf/aAAgBAwEBPxDKmVMqOZJH/8QAGxEAAgIDAQAAAAAAAAAAAAAAAAERITFRYZH/2gAIAQIBAT8QQQQi16ewtusK2f/EABcQAAMBAAAAAAAAAAAAAAAAAAAB8WH/2gAIAQEAAT8Qmk0mi8hJp//Z");
        let img = decode(&data).unwrap();
        assert_eq!((img.width, img.height), (16, 16));
        // Reference pixels from libjpeg (Pillow) decoding the same file.
        for (x, y, want) in [
            (0, 0, [0, 0, 0]),
            (15, 15, [232, 232, 20]),
            (8, 8, [125, 134, 139]),
            (3, 12, [52, 192, 155]),
            (12, 3, [188, 49, 116]),
        ] {
            let got = img.pixel(x, y);
            for c in 0..3 {
                assert!(
                    (got[c] as i32 - want[c] as i32).abs() <= 3,
                    "pixel ({},{}) = {:?}, want {:?}",
                    x,
                    y,
                    got,
                    want
                );
            }
        }
    }

    #[test]
    fn rejects_junk() {
        assert!(decode(b"not a jpeg").is_err());
        assert!(!sniff(b"\x89PNG"));
    }
}
