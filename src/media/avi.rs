//! Uncompressed RGB AVI writer (BI_RGB, 24-bit, bottom-up frames).
//!
//! This is the first real video container of the native engine: no codec
//! licensing, no external libraries, playable by most desktop players. Sizes
//! are computed up front so frames stream straight to disk with no seeking.

use super::png::Image;
use crate::util::{LogicError, Result};
use std::io::Write;

pub struct AviWriter<W: Write> {
    out: W,
    width: u32,
    height: u32,
    fps: f64,
    frame_size: u32,
    padded: u32,
    total: u32,
    written: u32,
    offsets: Vec<u32>,
    movi_start: u64,
}

impl<W: Write> AviWriter<W> {
    pub fn new(mut out: W, width: u32, height: u32, fps: f64, frames: u32) -> Result<AviWriter<W>> {
        if width == 0 || height == 0 {
            return Err(LogicError::invalid("AVI needs a non-empty canvas"));
        }
        if !(fps > 0.0) || frames == 0 {
            return Err(LogicError::invalid("AVI needs positive fps and frames"));
        }
        let frame_size = width
            .checked_mul(height)
            .and_then(|v| v.checked_mul(3))
            .ok_or_else(|| LogicError::invalid("frame too large"))?;
        let padded = frame_size + (frame_size & 1);
        let rate = (fps * 1000.0).round().max(1.0) as u32;
        let scale = 1000u32;

        let hdrl_body = 4 + (8 + 56) + 8 + 4 + (8 + 56) + (8 + 40);
        let movi_body = 4 + frames as u64 * (8 + padded as u64);
        let idx1 = 16 * frames as u64;
        let riff_size = 4 + (8 + hdrl_body as u64) + (8 + movi_body) + (8 + idx1);

        write_all(&mut out, b"RIFF")?;
        write_u32(&mut out, riff_size.min(u32::MAX as u64) as u32)?;
        write_all(&mut out, b"AVI ")?;

        write_all(&mut out, b"LIST")?;
        write_u32(&mut out, hdrl_body as u32)?;
        write_all(&mut out, b"hdrl")?;

        write_all(&mut out, b"avih")?;
        write_u32(&mut out, 56)?;
        write_u32(&mut out, (1_000_000.0 / fps).round() as u32)?; // usec per frame
        write_u32(&mut out, (frame_size as f64 * fps) as u32)?;
        write_u32(&mut out, 0)?;
        write_u32(&mut out, 0x10)?; // AVIF_HASINDEX
        write_u32(&mut out, frames)?;
        write_u32(&mut out, 0)?;
        write_u32(&mut out, 1)?; // streams
        write_u32(&mut out, frame_size)?;
        write_u32(&mut out, width)?;
        write_u32(&mut out, height)?;
        for _ in 0..4 {
            write_u32(&mut out, 0)?;
        }

        write_all(&mut out, b"LIST")?;
        write_u32(&mut out, 4 + (8 + 56) + (8 + 40) + 8)?;
        write_all(&mut out, b"strl")?;
        write_all(&mut out, b"strh")?;
        write_u32(&mut out, 56)?;
        write_all(&mut out, b"vids")?;
        write_all(&mut out, b"DIB ")?;
        write_u32(&mut out, 0)?; // flags
        write_u16(&mut out, 0)?; // priority
        write_u16(&mut out, 0)?; // language
        write_u32(&mut out, 0)?; // initial frames
        write_u32(&mut out, scale)?;
        write_u32(&mut out, rate)?;
        write_u32(&mut out, 0)?; // start
        write_u32(&mut out, frames)?;
        write_u32(&mut out, frame_size)?;
        write_u32(&mut out, 0xFFFF_FFFF)?; // quality
        write_u32(&mut out, 0)?; // sample size
        write_u16(&mut out, 0)?;
        write_u16(&mut out, 0)?;
        write_u16(&mut out, width.min(u16::MAX as u32) as u16)?;
        write_u16(&mut out, height.min(u16::MAX as u32) as u16)?;

        write_all(&mut out, b"strf")?;
        write_u32(&mut out, 40)?;
        write_u32(&mut out, 40)?; // biSize
        write_u32(&mut out, width)?;
        write_u32(&mut out, height)?; // positive: bottom-up
        write_u16(&mut out, 1)?; // planes
        write_u16(&mut out, 24)?; // bit count
        write_u32(&mut out, 0)?; // BI_RGB
        write_u32(&mut out, frame_size)?;
        write_u32(&mut out, 0)?;
        write_u32(&mut out, 0)?;
        write_u32(&mut out, 0)?;
        write_u32(&mut out, 0)?;

        write_all(&mut out, b"LIST")?;
        write_u32(&mut out, movi_body.min(u32::MAX as u64) as u32)?;
        write_all(&mut out, b"movi")?;

        Ok(AviWriter {
            out,
            width,
            height,
            fps,
            frame_size,
            padded,
            total: frames,
            written: 0,
            offsets: Vec::with_capacity(frames as usize),
            movi_start: 0,
        })
    }

    /// Push the next frame. Frames are written bottom-up as BI_RGB expects.
    pub fn add_frame(&mut self, img: &Image) -> Result<()> {
        if img.width != self.width || img.height != self.height {
            return Err(LogicError::invalid(format!(
                "AVI frame is {}x{}, expected {}x{}",
                img.width, img.height, self.width, self.height
            )));
        }
        if self.written >= self.total {
            return Err(LogicError::invalid("AVI received more frames than declared"));
        }
        // Offset is relative to the start of the movi list's "movi" fourcc.
        let offset = 4 + (self.written as u32) * (8 + self.padded);
        let _ = self.movi_start;
        self.offsets.push(offset);
        write_all(&mut self.out, b"00db")?;
        write_u32(&mut self.out, self.frame_size)?;
        for y in (0..self.height).rev() {
            for x in 0..self.width {
                let px = img.pixel(x, y);
                write_all(&mut self.out, &[px[2], px[1], px[0]])?;
            }
        }
        if self.frame_size & 1 != 0 {
            write_all(&mut self.out, &[0])?;
        }
        self.written += 1;
        Ok(())
    }

    pub fn finish(mut self) -> Result<W> {
        if self.written != self.total {
            return Err(LogicError::invalid(format!(
                "AVI declared {} frames, wrote {}",
                self.total, self.written
            )));
        }
        let _ = self.fps;
        write_all(&mut self.out, b"idx1")?;
        write_u32(&mut self.out, self.total * 16)?;
        for off in &self.offsets {
            write_all(&mut self.out, b"00db")?;
            write_u32(&mut self.out, 0x10)?;
            write_u32(&mut self.out, *off)?;
            write_u32(&mut self.out, self.frame_size)?;
        }
        Ok(self.out)
    }
}

fn write_all<W: Write>(out: &mut W, bytes: &[u8]) -> Result<()> {
    out.write_all(bytes)
        .map_err(|e| LogicError::io(format!("avi write: {}", e)))
}

fn write_u32<W: Write>(out: &mut W, v: u32) -> Result<()> {
    write_all(out, &v.to_le_bytes())
}

fn write_u16<W: Write>(out: &mut W, v: u16) -> Result<()> {
    write_all(out, &v.to_le_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn be32(data: &[u8], at: usize) -> u32 {
        u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
    }

    #[test]
    fn riff_layout_is_consistent() {
        let mut w = AviWriter::new(Vec::new(), 4, 2, 24.0, 3).unwrap();
        for i in 0..3 {
            let img = Image::filled(4, 2, [i, 2, 3, 255]);
            w.add_frame(&img).unwrap();
        }
        let out = w.finish().unwrap();
        assert_eq!(&out[..4], b"RIFF");
        assert_eq!(be32(&out, 4) as usize + 8, out.len());
        assert_eq!(&out[8..12], b"AVI ");
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("00db"));
        assert!(text.contains("idx1"));
        assert_eq!(text.matches("00db").count(), 6); // 3 chunks + 3 index entries
        assert_eq!(text.matches("avih").count(), 1);
        assert_eq!(text.matches("strh").count(), 1);
    }

    #[test]
    fn rejects_wrong_size_and_count() {
        let mut w = AviWriter::new(Vec::new(), 2, 2, 30.0, 1).unwrap();
        assert!(w.add_frame(&Image::filled(3, 2, [0, 0, 0, 255])).is_err());
        let w = AviWriter::new(Vec::new(), 2, 2, 30.0, 2).unwrap();
        assert!(w.finish().is_err());
    }
}
