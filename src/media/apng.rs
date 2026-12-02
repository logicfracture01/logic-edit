//! Animated PNG writer: the dependency-free answer for short motion outputs.
//!
//! Every frame is a full-canvas RGBA image with its own zlib stream, using
//! dispose=background and blend=source. Simple, valid, seek-free.

use super::png::{self, Image};
use crate::util::{LogicError, Result};
use std::io::Write;

#[allow(dead_code)]
pub struct ApngWriter<W: Write> {
    out: W,
    width: u32,
    height: u32,
    delay_num: u16,
    delay_den: u16,
    frames: u32,
    seq: u32,
    finished: bool,
}

#[allow(dead_code)]
impl<W: Write> ApngWriter<W> {
    pub fn new(mut out: W, width: u32, height: u32, fps: f64) -> Result<ApngWriter<W>> {
        if width == 0 || height == 0 {
            return Err(LogicError::invalid("APNG needs a non-empty canvas"));
        }
        if !(fps > 0.0) {
            return Err(LogicError::invalid("APNG needs a positive fps"));
        }
        // Keep the rational delay small and exact enough for common rates.
        let (num, den) = delay_for(fps);
        out.write_all(b"\x89PNG\r\n\x1a\n")
            .map_err(|e| LogicError::io(format!("apng write: {}", e)))?;
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        write_chunk(&mut out, b"IHDR", &ihdr)?;
        Ok(ApngWriter {
            out,
            width,
            height,
            delay_num: num,
            delay_den: den,
            frames: 0,
            seq: 0,
            finished: false,
        })
    }

    pub fn add_frame(&mut self, img: &Image) -> Result<()> {
        if img.width != self.width || img.height != self.height {
            return Err(LogicError::invalid(format!(
                "APNG frame is {}x{}, expected {}x{}",
                img.width, img.height, self.width, self.height
            )));
        }
        if self.finished {
            return Err(LogicError::invalid("APNG already finished"));
        }
        if self.frames == 0 {
            // No acTL was written, so this is a plain still PNG.
            let raw = frame_raw(img);
            write_chunk(&mut self.out, b"IDAT", &png::zlib_store(&raw))?;
            self.frames += 1;
            return Ok(());
        }
        Err(LogicError::invalid(
            "use ApngWriter::new_animated when adding more than one frame",
        ))
    }

    pub fn finish(mut self) -> Result<W> {
        write_chunk(&mut self.out, b"IEND", &[])?;
        self.finished = true;
        Ok(self.out)
    }
}

/// Animated writer with a known frame count (APNG requires acTL up front).
pub struct ApngAnimation<W: Write> {
    out: W,
    width: u32,
    height: u32,
    delay_num: u16,
    delay_den: u16,
    frames_left: u32,
    seq: u32,
    first: bool,
    finished: bool,
}

impl<W: Write> ApngAnimation<W> {
    pub fn new(mut out: W, width: u32, height: u32, fps: f64, frames: u32) -> Result<Self> {
        if frames == 0 {
            return Err(LogicError::invalid("APNG animation needs at least one frame"));
        }
        let (num, den) = delay_for(fps);
        out.write_all(b"\x89PNG\r\n\x1a\n")
            .map_err(|e| LogicError::io(format!("apng write: {}", e)))?;
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        write_chunk(&mut out, b"IHDR", &ihdr)?;
        let mut actl = Vec::with_capacity(8);
        actl.extend_from_slice(&frames.to_be_bytes());
        actl.extend_from_slice(&0u32.to_be_bytes()); // loop forever
        write_chunk(&mut out, b"acTL", &actl)?;
        Ok(ApngAnimation {
            out,
            width,
            height,
            delay_num: num,
            delay_den: den,
            frames_left: frames,
            seq: 0,
            first: true,
            finished: false,
        })
    }

    pub fn add_frame(&mut self, img: &Image) -> Result<()> {
        if img.width != self.width || img.height != self.height {
            return Err(LogicError::invalid("APNG frame size mismatch"));
        }
        if self.frames_left == 0 {
            return Err(LogicError::invalid("APNG received more frames than declared"));
        }
        if self.finished {
            return Err(LogicError::invalid("APNG already finished"));
        }
        let raw = frame_raw(img);
        let zdata = png::zlib_store(&raw);
        let fctl = self.fctl();
        write_chunk(&mut self.out, b"fcTL", &fctl)?;
        self.seq += 1;
        if self.first {
            write_chunk(&mut self.out, b"IDAT", &zdata)?;
            self.first = false;
        } else {
            let mut fdat = Vec::with_capacity(4 + zdata.len());
            fdat.extend_from_slice(&self.seq.to_be_bytes());
            self.seq += 1;
            fdat.extend_from_slice(&zdata);
            write_chunk(&mut self.out, b"fdAT", &fdat)?;
        }
        self.frames_left -= 1;
        Ok(())
    }

    fn fctl(&self) -> Vec<u8> {
        let mut f = Vec::with_capacity(26);
        f.extend_from_slice(&self.seq.to_be_bytes());
        f.extend_from_slice(&self.width.to_be_bytes());
        f.extend_from_slice(&self.height.to_be_bytes());
        f.extend_from_slice(&0u32.to_be_bytes()); // x
        f.extend_from_slice(&0u32.to_be_bytes()); // y
        f.extend_from_slice(&self.delay_num.to_be_bytes());
        f.extend_from_slice(&self.delay_den.to_be_bytes());
        f.push(0); // dispose: none
        f.push(0); // blend: source
        f
    }

    pub fn finish(mut self) -> Result<W> {
        if self.frames_left != 0 {
            return Err(LogicError::invalid(format!(
                "APNG declared more frames than supplied ({} missing)",
                self.frames_left
            )));
        }
        write_chunk(&mut self.out, b"IEND", &[])?;
        self.finished = true;
        Ok(self.out)
    }
}

fn frame_raw(img: &Image) -> Vec<u8> {
    let stride = img.width as usize * 4;
    let mut raw = Vec::with_capacity((stride + 1) * img.height as usize);
    for y in 0..img.height as usize {
        raw.push(0);
        raw.extend_from_slice(&img.pixels[y * stride..(y + 1) * stride]);
    }
    raw
}

fn delay_for(fps: f64) -> (u16, u16) {
    for den in [1000u16, 100, 60, 30, 24, 25, 50] {
        let num = (den as f64 / fps).round();
        if num >= 1.0 && num <= u16::MAX as f64 && (num / den as f64 - 1.0 / fps).abs() < 0.0005 {
            return (num as u16, den);
        }
    }
    (1, fps.round().clamp(1.0, u16::MAX as f64) as u16)
}

fn write_chunk<W: Write>(out: &mut W, kind: &[u8; 4], body: &[u8]) -> Result<()> {
    out.write_all(&(body.len() as u32).to_be_bytes())
        .and_then(|_| out.write_all(kind))
        .and_then(|_| out.write_all(body))
        .map_err(|e| LogicError::io(format!("apng write: {}", e)))?;
    let mut crc_data = Vec::with_capacity(4 + body.len());
    crc_data.extend_from_slice(kind);
    crc_data.extend_from_slice(body);
    out.write_all(&png::crc32(&crc_data).to_be_bytes())
        .map_err(|e| LogicError::io(format!("apng write: {}", e)))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn animation_has_expected_chunks() {
        let mut w = ApngAnimation::new(Vec::new(), 2, 2, 24.0, 3).unwrap();
        for i in 0..3 {
            let img = Image::filled(2, 2, [i * 80, 0, 0, 255]);
            w.add_frame(&img).unwrap();
        }
        let out = w.finish().unwrap();
        assert_eq!(&out[..8], b"\x89PNG\r\n\x1a\n");
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("acTL"));
        assert!(text.contains("fcTL"));
        assert!(text.contains("fdAT"));
        assert_eq!(text.matches("fcTL").count(), 3);
        assert_eq!(text.matches("fdAT").count(), 2);
    }

    #[test]
    fn declared_frame_count_is_enforced() {
        let mut w = ApngAnimation::new(Vec::new(), 1, 1, 10.0, 2).unwrap();
        w.add_frame(&Image::filled(1, 1, [0, 0, 0, 255])).unwrap();
        assert!(w.finish().is_err());
    }
}
