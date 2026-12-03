//! Uncompressed RGB AVI writer with optional 16-bit PCM audio.
//!
//! Video is BI_RGB 24-bit, bottom-up. Audio is a second stream (`01wb`) written
//! after the video chunks in one-second blocks. All sizes and index offsets are
//! computed before the first byte is written, so frames stream to disk without
//! seeking and a truncated file is detectable by its own header sizes.

use super::png::Image;
use super::wav::Audio;
use crate::util::{LogicError, Result};
use std::io::Write;

pub struct AviWriter<W: Write> {
    out: W,
    width: u32,
    height: u32,
    frame_size: u32,
    padded: u32,
    total: u32,
    written: u32,
    offsets: Vec<u32>,
    audio: Option<Audio>,
    audio_chunk_frames: usize,
    audio_chunks: u32,
    audio_written: bool,
}

impl<W: Write> AviWriter<W> {
    #[allow(dead_code)]
    pub fn new(out: W, width: u32, height: u32, fps: f64, frames: u32) -> Result<AviWriter<W>> {
        AviWriter::new_with_audio(out, width, height, fps, frames, None)
    }

    pub fn new_with_audio(
        mut out: W,
        width: u32,
        height: u32,
        fps: f64,
        frames: u32,
        audio: Option<Audio>,
    ) -> Result<AviWriter<W>> {
        if width == 0 || height == 0 {
            return Err(LogicError::invalid("AVI needs a non-empty canvas"));
        }
        if !(fps > 0.0) || frames == 0 {
            return Err(LogicError::invalid("AVI needs positive fps and frames"));
        }
        // BI_RGB rows are padded to a 4-byte boundary. Widths whose byte
        // count is not a multiple of four still need the padding bytes.
        let row_bytes = width
            .checked_mul(3)
            .ok_or_else(|| LogicError::invalid("frame too large"))?;
        let stride = row_bytes + ((4 - row_bytes % 4) % 4);
        let frame_size = stride
            .checked_mul(height)
            .ok_or_else(|| LogicError::invalid("frame too large"))?;
        let padded = frame_size;

        let audio = match audio {
            Some(a) if a.frames() > 0 => {
                if a.channels == 0 || a.sample_rate == 0 {
                    return Err(LogicError::invalid("AVI audio has no format"));
                }
                Some(a)
            }
            _ => None,
        };
        let rate = audio.as_ref().map(|a| a.sample_rate).unwrap_or(0);
        let channels = audio.as_ref().map(|a| a.channels).unwrap_or(0);
        let block_align = channels as u32 * 2;
        let audio_bytes = audio
            .as_ref()
            .map(|a| a.frames() as u64 * block_align as u64)
            .unwrap_or(0);
        let chunk_frames = rate.max(1) as usize; // up to one second per chunk
        let audio_chunks = if audio_bytes == 0 {
            0
        } else {
            ((audio.as_ref().unwrap().frames() + chunk_frames - 1) / chunk_frames) as u32
        };
        // Rounding in chunking must not change the declared byte total.
        let mut chunk_bytes_total = 0u64;
        if let Some(a) = &audio {
            for i in 0..audio_chunks as usize {
                let start = i * chunk_frames;
                let end = ((i + 1) * chunk_frames).min(a.frames());
                chunk_bytes_total += ((end - start) * block_align as usize) as u64;
            }
        }
        debug_assert_eq!(chunk_bytes_total, audio_bytes);

        let video_strl = 8 + 4 + (8 + 56) + (8 + 40);
        let audio_strl = 8 + 4 + (8 + 56) + (8 + 18);
        let hdrl_body = 4 + (8 + 56) + video_strl + if audio.is_some() { audio_strl } else { 0 };
        let movi_body = 4 + frames as u64 * (8 + padded as u64) + audio_chunks as u64 * 8 + audio_bytes;
        let idx1 = 16 * (frames as u64 + audio_chunks as u64);
        let riff_size = 4 + (8 + hdrl_body as u64) + (8 + movi_body) + (8 + idx1);

        write_all(&mut out, b"RIFF")?;
        write_u32(&mut out, riff_size.min(u32::MAX as u64) as u32)?;
        write_all(&mut out, b"AVI ")?;

        // ---- hdrl ----
        write_all(&mut out, b"LIST")?;
        write_u32(&mut out, hdrl_body as u32)?;
        write_all(&mut out, b"hdrl")?;
        write_all(&mut out, b"avih")?;
        write_u32(&mut out, 56)?;
        write_u32(&mut out, (1_000_000.0 / fps).round() as u32)?;
        let bytes_per_sec = (frame_size as f64 * fps) as u32
            + rate.saturating_mul(block_align);
        write_u32(&mut out, bytes_per_sec)?;
        write_u32(&mut out, 0)?;
        write_u32(&mut out, 0x10)?; // AVIF_HASINDEX
        write_u32(&mut out, frames)?;
        write_u32(&mut out, 0)?;
        write_u32(&mut out, if audio.is_some() { 2 } else { 1 })?;
        write_u32(&mut out, frame_size.max(rate * block_align))?;
        write_u32(&mut out, width)?;
        write_u32(&mut out, height)?;
        for _ in 0..4 {
            write_u32(&mut out, 0)?;
        }

        // video stream
        write_all(&mut out, b"LIST")?;
        write_u32(&mut out, (video_strl - 8) as u32)?;
        write_all(&mut out, b"strl")?;
        write_all(&mut out, b"strh")?;
        write_u32(&mut out, 56)?;
        write_all(&mut out, b"vids")?;
        write_all(&mut out, b"DIB ")?;
        write_u32(&mut out, 0)?;
        write_u16(&mut out, 0)?;
        write_u16(&mut out, 0)?;
        write_u32(&mut out, 0)?;
        write_u32(&mut out, 1000)?; // scale
        write_u32(&mut out, (fps * 1000.0).round().max(1.0) as u32)?; // rate
        write_u32(&mut out, 0)?;
        write_u32(&mut out, frames)?;
        write_u32(&mut out, frame_size)?;
        write_u32(&mut out, 0xFFFF_FFFF)?;
        write_u32(&mut out, 0)?;
        write_u16(&mut out, 0)?;
        write_u16(&mut out, 0)?;
        write_u16(&mut out, width.min(u16::MAX as u32) as u16)?;
        write_u16(&mut out, height.min(u16::MAX as u32) as u16)?;
        write_all(&mut out, b"strf")?;
        write_u32(&mut out, 40)?;
        write_u32(&mut out, 40)?;
        write_u32(&mut out, width)?;
        write_u32(&mut out, height)?;
        write_u16(&mut out, 1)?;
        write_u16(&mut out, 24)?;
        write_u32(&mut out, 0)?;
        write_u32(&mut out, frame_size)?;
        write_u32(&mut out, 0)?;
        write_u32(&mut out, 0)?;
        write_u32(&mut out, 0)?;
        write_u32(&mut out, 0)?;

        // audio stream
        if let Some(a) = &audio {
            write_all(&mut out, b"LIST")?;
            write_u32(&mut out, (audio_strl - 8) as u32)?;
            write_all(&mut out, b"strl")?;
            write_all(&mut out, b"strh")?;
            write_u32(&mut out, 56)?;
            write_all(&mut out, b"auds")?;
            write_u32(&mut out, 0)?; // PCM handler
            write_u32(&mut out, 0)?;
            write_u16(&mut out, 0)?;
            write_u16(&mut out, 0)?;
            write_u32(&mut out, 0)?;
            write_u32(&mut out, block_align)?; // scale
            write_u32(&mut out, a.sample_rate * block_align)?; // rate = bytes/sec
            write_u32(&mut out, 0)?;
            write_u32(&mut out, a.frames() as u32)?;
            write_u32(&mut out, rate * block_align)?;
            write_u32(&mut out, 0xFFFF_FFFF)?;
            write_u32(&mut out, block_align)?;
            write_u16(&mut out, 0)?;
            write_u16(&mut out, 0)?;
            write_u16(&mut out, 0)?;
            write_u16(&mut out, 0)?;
            write_all(&mut out, b"strf")?;
            write_u32(&mut out, 18)?;
            write_u16(&mut out, 1)?; // PCM
            write_u16(&mut out, a.channels)?;
            write_u32(&mut out, a.sample_rate)?;
            write_u32(&mut out, a.sample_rate * block_align)?;
            write_u16(&mut out, block_align as u16)?;
            write_u16(&mut out, 16)?;
            write_u16(&mut out, 0)?;
        }

        // ---- movi ----
        write_all(&mut out, b"LIST")?;
        write_u32(&mut out, movi_body.min(u32::MAX as u64) as u32)?;
        write_all(&mut out, b"movi")?;

        Ok(AviWriter {
            out,
            width,
            height,
            frame_size,
            padded,
            total: frames,
            written: 0,
            offsets: Vec::with_capacity(frames as usize),
            audio,
            audio_chunk_frames: chunk_frames,
            audio_chunks,
            audio_written: false,
        })
    }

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
        let offset = 4 + self.written * (8 + self.padded);
        self.offsets.push(offset);
        write_all(&mut self.out, b"00db")?;
        write_u32(&mut self.out, self.frame_size)?;
        let row_bytes = self.width as usize * 3;
        let stride = self.frame_size as usize / self.height as usize;
        let pad = stride.saturating_sub(row_bytes);
        for y in (0..self.height).rev() {
            for x in 0..self.width {
                let px = img.pixel(x, y);
                write_all(&mut self.out, &[px[2], px[1], px[0]])?;
            }
            for _ in 0..pad {
                write_all(&mut self.out, &[0])?;
            }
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
        if let Some(audio) = self.audio.take() {
            let block_align = audio.channels as usize * 2;
            let mut chunk_offsets = Vec::with_capacity(self.audio_chunks as usize);
            let mut off = 4 + self.total * (8 + self.padded);
            for i in 0..self.audio_chunks as usize {
                let start = i * self.audio_chunk_frames;
                let end = ((i + 1) * self.audio_chunk_frames).min(audio.frames());
                let bytes = (end - start) * block_align;
                chunk_offsets.push(off);
                write_all(&mut self.out, b"01wb")?;
                write_u32(&mut self.out, bytes as u32)?;
                for f in start..end {
                    for c in 0..audio.channels as usize {
                        let v = (audio.sample(f, c).clamp(-1.0, 1.0) * 32767.0).round() as i16;
                        write_all(&mut self.out, &v.to_le_bytes())?;
                    }
                }
                off += 8 + bytes as u32;
                self.audio_written = true;
            }
            write_all(&mut self.out, b"idx1")?;
            write_u32(&mut self.out, (self.total + self.audio_chunks) * 16)?;
            for off in &self.offsets {
                write_all(&mut self.out, b"00db")?;
                write_u32(&mut self.out, 0x10)?;
                write_u32(&mut self.out, *off)?;
                write_u32(&mut self.out, self.frame_size)?;
            }
            for (i, off) in chunk_offsets.iter().enumerate() {
                let s = i * self.audio_chunk_frames;
                let e = ((i + 1) * self.audio_chunk_frames).min(audio.frames());
                write_all(&mut self.out, b"01wb")?;
                write_u32(&mut self.out, 0)?;
                write_u32(&mut self.out, *off)?;
                write_u32(&mut self.out, ((e - s) * block_align) as u32)?;
            }
        } else {
            write_all(&mut self.out, b"idx1")?;
            write_u32(&mut self.out, self.total * 16)?;
            for off in &self.offsets {
                write_all(&mut self.out, b"00db")?;
                write_u32(&mut self.out, 0x10)?;
                write_u32(&mut self.out, *off)?;
                write_u32(&mut self.out, self.frame_size)?;
            }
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

    fn tone(rate: u32, channels: u16, frames: usize) -> Audio {
        let mut samples = Vec::with_capacity(frames * channels as usize);
        for f in 0..frames {
            let v = (f as f32 * 0.01).sin() * 0.4;
            for _ in 0..channels {
                samples.push(v);
            }
        }
        Audio {
            sample_rate: rate,
            channels,
            samples,
        }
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
        assert_eq!(text.matches("00db").count(), 6);
        assert_eq!(text.matches("avih").count(), 1);
        assert_eq!(text.matches("strh").count(), 1);
    }

    #[test]
    fn audio_stream_sizes_are_consistent() {
        let audio = tone(8000, 1, 9000); // 1.125 s -> two 8000-frame chunks
        let mut w = AviWriter::new_with_audio(Vec::new(), 4, 2, 10.0, 2, Some(audio)).unwrap();
        for _ in 0..2 {
            w.add_frame(&Image::filled(4, 2, [1, 2, 3, 255])).unwrap();
        }
        let out = w.finish().unwrap();
        assert_eq!(be32(&out, 4) as usize + 8, out.len());
        let text = String::from_utf8_lossy(&out);
        assert_eq!(text.matches("01wb").count(), 4); // 2 chunks + 2 index entries
        assert!(text.contains("auds"));
        assert_eq!(text.matches("strh").count(), 2);
    }

    #[test]
    fn rejects_wrong_size_and_count() {
        let mut w = AviWriter::new(Vec::new(), 2, 2, 30.0, 1).unwrap();
        assert!(w.add_frame(&Image::filled(3, 2, [0, 0, 0, 255])).is_err());
        let w = AviWriter::new(Vec::new(), 2, 2, 30.0, 2).unwrap();
        assert!(w.finish().is_err());
    }
}
