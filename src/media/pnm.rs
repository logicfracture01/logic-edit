//! Netpbm (PPM/PGM) decode/encode. Handy for fixtures and for a codec that
//! needs no compression at all.

use super::png::Image;
use crate::util::{LogicError, Result};

pub fn decode(data: &[u8]) -> Result<Image> {
    let mut p = Reader { data, at: 0 };
    let magic = p.token()?;
    let (channels, ascii) = match magic.as_str() {
        "P6" => (3, false),
        "P5" => (1, false),
        "P3" => (3, true),
        "P2" => (1, true),
        _ => return Err(LogicError::invalid("not a PPM/PGM file")),
    };
    let width = p.number()? as u32;
    let height = p.number()? as u32;
    let maxval = p.number()?;
    if width == 0 || height == 0 || maxval == 0 || maxval > 65535 {
        return Err(LogicError::invalid("bad PNM header"));
    }
    super::check_canvas(width, height)?;
    let mut img = Image::try_new(width, height)?;
    if ascii {
        for y in 0..height {
            for x in 0..width {
                let rgba = if channels == 3 {
                    let r = p.number()?;
                    let g = p.number()?;
                    let b = p.number()?;
                    [scale(r, maxval), scale(g, maxval), scale(b, maxval), 255]
                } else {
                    let v = scale(p.number()?, maxval);
                    [v, v, v, 255]
                };
                put(&mut img, x, y, rgba);
            }
        }
    } else {
        p.single_space()?;
        let bytes_per = if maxval > 255 { 2 } else { 1 };
        let need = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(channels))
            .and_then(|n| n.checked_mul(bytes_per))
            .ok_or_else(|| LogicError::invalid("PNM image is too large"))?;
        if p.data.len() < p.at + need {
            return Err(LogicError::invalid("PNM pixel data truncated"));
        }
        let mut at = p.at;
        for y in 0..height {
            for x in 0..width {
                let mut sample = || -> u32 {
                    let v = if bytes_per == 2 {
                        let v = u16::from_be_bytes([p.data[at], p.data[at + 1]]) as u32;
                        at += 2;
                        v
                    } else {
                        let v = p.data[at] as u32;
                        at += 1;
                        v
                    };
                    v
                };
                let rgba = if channels == 3 {
                    let (r, g, b) = (sample(), sample(), sample());
                    [scale(r, maxval), scale(g, maxval), scale(b, maxval), 255]
                } else {
                    let v = scale(sample(), maxval);
                    [v, v, v, 255]
                };
                put(&mut img, x, y, rgba);
            }
        }
    }
    Ok(img)
}

pub fn encode_ppm(img: &Image) -> Vec<u8> {
    let mut out = format!("P6\n{} {}\n255\n", img.width, img.height).into_bytes();
    out.reserve(img.width as usize * img.height as usize * 3);
    for px in img.pixels.chunks_exact(4) {
        out.push(px[0]);
        out.push(px[1]);
        out.push(px[2]);
    }
    out
}

fn scale(v: u32, maxval: u32) -> u8 {
    ((v as u64 * 255 + maxval as u64 / 2) / maxval as u64) as u8
}

fn put(img: &mut Image, x: u32, y: u32, rgba: [u8; 4]) {
    let i = ((y * img.width + x) * 4) as usize;
    img.pixels[i..i + 4].copy_from_slice(&rgba);
}

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn skip_ws(&mut self) {
        loop {
            while self.at < self.data.len()
                && matches!(self.data[self.at], b' ' | b'\t' | b'\r' | b'\n')
            {
                self.at += 1;
            }
            if self.at < self.data.len() && self.data[self.at] == b'#' {
                while self.at < self.data.len() && self.data[self.at] != b'\n' {
                    self.at += 1;
                }
            } else {
                break;
            }
        }
    }
    fn token(&mut self) -> Result<String> {
        self.skip_ws();
        let start = self.at;
        while self.at < self.data.len()
            && !matches!(self.data[self.at], b' ' | b'\t' | b'\r' | b'\n' | b'#')
        {
            self.at += 1;
        }
        if start == self.at {
            return Err(LogicError::invalid("unexpected end of PNM header"));
        }
        String::from_utf8(self.data[start..self.at].to_vec())
            .map_err(|_| LogicError::invalid("bad PNM header"))
    }
    fn number(&mut self) -> Result<u32> {
        let t = self.token()?;
        t.parse()
            .map_err(|_| LogicError::invalid(format!("bad PNM number \"{}\"", t)))
    }
    /// Exactly one whitespace byte separates ASCII headers from binary samples.
    fn single_space(&mut self) -> Result<()> {
        if self.at >= self.data.len() {
            return Err(LogicError::invalid("PNM missing raster"));
        }
        if !matches!(self.data[self.at], b' ' | b'\t' | b'\r' | b'\n') {
            return Err(LogicError::invalid("PNM header not terminated"));
        }
        self.at += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_absurd_dimensions() {
        assert!(decode(b"P6\n1000000000 1\n255\n").is_err());
        assert!(decode(b"P6\n65535 65535\n255\n").is_err());
    }

    #[test]
    fn ppm_roundtrip() {
        let img = Image::filled(3, 2, [10, 20, 30, 255]);
        let data = encode_ppm(&img);
        let back = decode(&data).unwrap();
        assert_eq!(back.width, 3);
        assert_eq!(back.pixel(1, 1), [10, 20, 30, 255]);
    }

    #[test]
    fn ascii_pgm() {
        let img = decode(b"P2\n2 1\n15\n0 15\n").unwrap();
        assert_eq!(img.pixel(0, 0)[0], 0);
        assert_eq!(img.pixel(1, 0)[0], 255);
    }

    #[test]
    fn binary_16bit_pgm() {
        let mut data = b"P5\n2 1\n65535\n".to_vec();
        data.extend_from_slice(&[0, 0, 0xFF, 0xFF]);
        let img = decode(&data).unwrap();
        assert_eq!(img.pixel(0, 0)[0], 0);
        assert_eq!(img.pixel(1, 0)[0], 255);
    }
}
