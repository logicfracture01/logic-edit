//! BMP decode/encode for 24/32-bit BI_RGB plus 8-bit paletted images.

use super::png::Image;
use crate::util::{LogicError, Result};

pub fn decode(data: &[u8]) -> Result<Image> {
    if data.len() < 26 || &data[..2] != b"BM" {
        return Err(LogicError::invalid("not a BMP file"));
    }
    let offset = u32::from_le_bytes([data[10], data[11], data[12], data[13]]) as usize;
    let dib = u32::from_le_bytes([data[14], data[15], data[16], data[17]]) as usize;
    if dib < 40 || data.len() < 14 + dib {
        return Err(LogicError::invalid("unsupported BMP header"));
    }
    let width_i = i32::from_le_bytes([data[18], data[19], data[20], data[21]]);
    let height_i = i32::from_le_bytes([data[22], data[23], data[24], data[25]]);
    let bpp = u16::from_le_bytes([data[28], data[29]]);
    let compression = u32::from_le_bytes([data[30], data[31], data[32], data[33]]);
    if !matches!(compression, 0 | 3) {
        return Err(LogicError::invalid("compressed BMP unsupported"));
    }
    if width_i <= 0 || height_i == 0 {
        return Err(LogicError::invalid("bad BMP dimensions"));
    }
    let width = width_i as u32;
    let height = height_i.unsigned_abs();
    let top_down = height_i < 0;
    super::check_canvas(width, height)?;
    let row_bytes = ((width as usize * bpp as usize + 31) / 32) * 4;
    let need = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| LogicError::invalid("BMP image is too large"))?;
    if offset.checked_add(need).map_or(true, |end| end > data.len()) {
        return Err(LogicError::invalid("BMP pixel data truncated"));
    }
    let palette: Vec<[u8; 4]> = if bpp <= 8 {
        let count = if compression == 0 { 1usize << bpp } else { 0 };
        let start = 14 + dib;
        let mut p = Vec::with_capacity(count);
        for i in 0..count {
            let at = start + i * 4;
            if at + 4 > data.len() {
                return Err(LogicError::invalid("BMP palette truncated"));
            }
            p.push([data[at + 2], data[at + 1], data[at], 255]);
        }
        p
    } else {
        Vec::new()
    };
    let mut img = Image::try_new(width, height)?;
    for y in 0..height {
        let src_y = if top_down { y } else { height - 1 - y };
        let row = offset + src_y as usize * row_bytes;
        for x in 0..width {
            let rgba = match bpp {
                24 => {
                    let at = row + x as usize * 3;
                    [data[at + 2], data[at + 1], data[at], 255]
                }
                32 => {
                    let at = row + x as usize * 4;
                    [data[at + 2], data[at + 1], data[at], 255]
                }
                8 => {
                    let idx = data[row + x as usize] as usize;
                    *palette
                        .get(idx)
                        .ok_or_else(|| LogicError::invalid("BMP palette index out of range"))?
                }
                _ => {
                    return Err(LogicError::invalid(format!(
                        "BMP bit depth {} unsupported",
                        bpp
                    )))
                }
            };
            let dst = ((y * width + x) * 4) as usize;
            img.pixels[dst..dst + 4].copy_from_slice(&rgba);
        }
    }
    Ok(img)
}

pub fn encode(img: &Image) -> Vec<u8> {
    let row_bytes = ((img.width as usize * 3 + 3) / 4) * 4;
    let pixel_bytes = row_bytes * img.height as usize;
    let file_size = 54 + pixel_bytes;
    let mut out = Vec::with_capacity(file_size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(img.width as i32).to_le_bytes());
    out.extend_from_slice(&(img.height as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(pixel_bytes as u32).to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for y in (0..img.height).rev() {
        let mut written = 0;
        for x in 0..img.width {
            let px = img.pixel(x, y);
            out.extend_from_slice(&[px[2], px[1], px[0]]);
            written += 3;
        }
        while written < row_bytes {
            out.push(0);
            written += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_absurd_dimensions() {
        let mut data = vec![0u8; 54];
        data[0..2].copy_from_slice(b"BM");
        data[10..14].copy_from_slice(&54u32.to_le_bytes());
        data[14..18].copy_from_slice(&40u32.to_le_bytes());
        data[18..22].copy_from_slice(&1_000_000_000i32.to_le_bytes());
        data[22..26].copy_from_slice(&1i32.to_le_bytes());
        data[28..30].copy_from_slice(&24u16.to_le_bytes());
        assert!(decode(&data).is_err());
    }

    #[test]
    fn roundtrip() {
        let mut img = Image::new(3, 2);
        img.pixels[0..4].copy_from_slice(&[1, 2, 3, 255]);
        img.pixels[4..8].copy_from_slice(&[200, 100, 50, 255]);
        let data = encode(&img);
        let back = decode(&data).unwrap();
        assert_eq!(back.width, 3);
        assert_eq!(back.height, 2);
        assert_eq!(back.pixel(0, 0), [1, 2, 3, 255]);
        assert_eq!(back.pixel(1, 0), [200, 100, 50, 255]);
    }

    #[test]
    fn rejects_junk() {
        assert!(decode(b"BMxx").is_err());
    }
}
