//! MJPEG AVI writer: variable-size JPEG frames, optional 16-bit PCM audio.
//!
//! Frame sizes are not known before encoding, so the RIFF/LIST sizes are
//! patched after the last chunk. The stream is written straight to the target
//! file; a killed render leaves an incomplete file, but the job journal and
//! frame cache let `jobs resume` rebuild it.

use super::wav::Audio;
use crate::util::{LogicError, Result};
use std::io::{Seek, SeekFrom, Write};

pub struct MjpegAviWriter<W: Write + Seek> {
    out: W,
    fps: f64,
    total: u32,
    written: u32,
    max_frame: u32,
    offsets: Vec<(u32, u32)>,
    audio: Option<Audio>,
    audio_chunk_frames: usize,
    audio_chunks: u32,
    riff_size_pos: u64,
    movi_size_pos: u64,
    movi_fourcc_pos: u64,
    maxbps_pos: u64,
}

impl<W: Write + Seek> MjpegAviWriter<W> {
    pub fn new_with_audio(
        mut out: W,
        width: u32,
        height: u32,
        fps: f64,
        frames: u32,
        audio: Option<Audio>,
    ) -> Result<MjpegAviWriter<W>> {
        if width == 0 || height == 0 {
            return Err(LogicError::invalid("AVI needs a non-empty canvas"));
        }
        if !(fps > 0.0) || frames == 0 {
            return Err(LogicError::invalid("AVI needs positive fps and frames"));
        }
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
        let chunk_frames = rate.max(1) as usize;
        let audio_chunks = if audio_bytes == 0 {
            0
        } else {
            ((audio.as_ref().unwrap().frames() + chunk_frames - 1) / chunk_frames) as u32
        };

        let video_strl = 8 + 4 + (8 + 56) + (8 + 40);
        let audio_strl = 8 + 4 + (8 + 56) + (8 + 18);
        let hdrl_body = 4 + (8 + 56) + video_strl + if audio.is_some() { audio_strl } else { 0 };
        let estimate = ((width as u64 * height as u64 * 3 / 4).max(1)) as u32;

        write_all(&mut out, b"RIFF")?;
        let riff_size_pos = out
            .stream_position()
            .map_err(|e| LogicError::io(format!("avi seek: {}", e)))?;
        write_u32(&mut out, 0)?;
        write_all(&mut out, b"AVI ")?;

        write_all(&mut out, b"LIST")?;
        write_u32(&mut out, hdrl_body)?;
        write_all(&mut out, b"hdrl")?;
        write_all(&mut out, b"avih")?;
        write_u32(&mut out, 56)?;
        write_u32(&mut out, (1_000_000.0 / fps).round() as u32)?;
        let maxbps_pos = out
            .stream_position()
            .map_err(|e| LogicError::io(format!("avi seek: {}", e)))?;
        write_u32(&mut out, estimate)?;
        write_u32(&mut out, 0)?;
        write_u32(&mut out, 0x10)?; // AVIF_HASINDEX
        write_u32(&mut out, frames)?;
        write_u32(&mut out, 0)?;
        write_u32(&mut out, if audio.is_some() { 2 } else { 1 })?;
        write_u32(&mut out, estimate)?;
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
        write_all(&mut out, b"MJPG")?;
        write_u32(&mut out, 0)?;
        write_u16(&mut out, 0)?;
        write_u16(&mut out, 0)?;
        write_u32(&mut out, 0)?;
        write_u32(&mut out, 1000)?; // scale
        write_u32(&mut out, (fps * 1000.0).round().max(1.0) as u32)?; // rate
        write_u32(&mut out, 0)?;
        write_u32(&mut out, frames)?;
        write_u32(&mut out, estimate)?;
        write_u32(&mut out, 0xFFFF_FFFF)?;
        write_u32(&mut out, 0)?; // sample size: variable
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
        write_all(&mut out, b"MJPG")?;
        write_u32(&mut out, estimate)?;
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
            write_u32(&mut out, 0)?;
            write_u32(&mut out, 0)?;
            write_u16(&mut out, 0)?;
            write_u16(&mut out, 0)?;
            write_u32(&mut out, 0)?;
            write_u32(&mut out, block_align)?;
            write_u32(&mut out, a.sample_rate * block_align)?;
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
        let movi_size_pos = out
            .stream_position()
            .map_err(|e| LogicError::io(format!("avi seek: {}", e)))?;
        write_u32(&mut out, 0)?;
        write_all(&mut out, b"movi")?;
        let movi_fourcc_pos = out
            .stream_position()
            .map_err(|e| LogicError::io(format!("avi seek: {}", e)))?
            - 4;

        Ok(MjpegAviWriter {
            out,
            fps,
            total: frames,
            written: 0,
            max_frame: 0,
            offsets: Vec::with_capacity(frames as usize),
            audio,
            audio_chunk_frames: chunk_frames,
            audio_chunks,
            riff_size_pos,
            movi_size_pos,
            movi_fourcc_pos,
            maxbps_pos,
        })
    }

    pub fn add_frame(&mut self, jpeg: &[u8]) -> Result<()> {
        if self.written >= self.total {
            return Err(LogicError::invalid("AVI received more frames than declared"));
        }
        if jpeg.len() < 4 || jpeg[0] != 0xff || jpeg[1] != 0xd8 {
            return Err(LogicError::invalid("MJPEG frame is not a JPEG stream"));
        }
        if jpeg.len() > u32::MAX as usize {
            return Err(LogicError::invalid("MJPEG frame is too large"));
        }
        let pos = self
            .out
            .stream_position()
            .map_err(|e| LogicError::io(format!("avi seek: {}", e)))?;
        let off = (pos - self.movi_fourcc_pos) as u32;
        self.offsets.push((off, jpeg.len() as u32));
        self.max_frame = self.max_frame.max(jpeg.len() as u32);
        write_all(&mut self.out, b"00dc")?;
        write_u32(&mut self.out, jpeg.len() as u32)?;
        write_all(&mut self.out, jpeg)?;
        if jpeg.len() % 2 == 1 {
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
        let mut audio_offsets = Vec::new();
        if let Some(audio) = self.audio.take() {
            let block_align = audio.channels as usize * 2;
            for i in 0..self.audio_chunks as usize {
                let start = i * self.audio_chunk_frames;
                let end = ((i + 1) * self.audio_chunk_frames).min(audio.frames());
                let bytes = (end - start) * block_align;
                let pos = self
                    .out
                    .stream_position()
                    .map_err(|e| LogicError::io(format!("avi seek: {}", e)))?;
                let off = (pos - self.movi_fourcc_pos) as u32;
                audio_offsets.push((off, bytes as u32));
                write_all(&mut self.out, b"01wb")?;
                write_u32(&mut self.out, bytes as u32)?;
                for f in start..end {
                    for c in 0..audio.channels as usize {
                        let v = (audio.sample(f, c).clamp(-1.0, 1.0) * 32767.0).round() as i16;
                        write_all(&mut self.out, &v.to_le_bytes())?;
                    }
                }
            }
        }

        let movi_end = self
            .out
            .stream_position()
            .map_err(|e| LogicError::io(format!("avi seek: {}", e)))?;
        write_all(&mut self.out, b"idx1")?;
        write_u32(&mut self.out, (self.offsets.len() + audio_offsets.len()) as u32 * 16)?;
        for (off, size) in &self.offsets {
            write_all(&mut self.out, b"00dc")?;
            write_u32(&mut self.out, 0x10)?;
            write_u32(&mut self.out, *off)?;
            write_u32(&mut self.out, *size)?;
        }
        for (off, size) in &audio_offsets {
            write_all(&mut self.out, b"01wb")?;
            write_u32(&mut self.out, 0)?;
            write_u32(&mut self.out, *off)?;
            write_u32(&mut self.out, *size)?;
        }

        let end = self
            .out
            .stream_position()
            .map_err(|e| LogicError::io(format!("avi seek: {}", e)))?;
        self.out
            .seek(SeekFrom::Start(self.movi_size_pos))
            .map_err(|e| LogicError::io(format!("avi seek: {}", e)))?;
        write_u32(
            &mut self.out,
            (movi_end.saturating_sub(self.movi_size_pos + 4)) as u32,
        )?;
        let maxbps = (self.max_frame as u64)
            .saturating_mul(self.fps.max(1.0) as u64)
            .min(u32::MAX as u64) as u32;
        self.out
            .seek(SeekFrom::Start(self.maxbps_pos))
            .map_err(|e| LogicError::io(format!("avi seek: {}", e)))?;
        write_u32(&mut self.out, maxbps.max(1))?;
        self.out
            .seek(SeekFrom::Start(self.riff_size_pos))
            .map_err(|e| LogicError::io(format!("avi seek: {}", e)))?;
        write_u32(
            &mut self.out,
            (end.saturating_sub(8)).min(u32::MAX as u64) as u32,
        )?;
        self.out
            .seek(SeekFrom::Start(end))
            .map_err(|e| LogicError::io(format!("avi seek: {}", e)))?;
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
    use crate::media::avi_reader::AviReader;
    use crate::media::jpeg_encode;
    use crate::media::png::Image;
    use std::io::Cursor;

    fn solid(w: u32, h: u32, rgba: [u8; 4]) -> Image {
        Image::filled(w, h, rgba)
    }

    #[test]
    fn mjpeg_avi_decodes_back() {
        let (w, h) = (16u32, 16u32);
        let a = solid(w, h, [220, 30, 30, 255]);
        let b = solid(w, h, [20, 40, 210, 255]);
        let ja = jpeg_encode::encode(&a, 90).unwrap();
        let jb = jpeg_encode::encode(&b, 90).unwrap();

        let mut wr = MjpegAviWriter::new_with_audio(Cursor::new(Vec::new()), w, h, 10.0, 2, None)
            .unwrap();
        wr.add_frame(&ja).unwrap();
        wr.add_frame(&jb).unwrap();
        let data = wr.finish().unwrap().into_inner();

        let rd = AviReader::parse(data).unwrap();
        assert_eq!((rd.width, rd.height), (w, h));
        let p0 = rd.frame(0).unwrap().pixel(8, 8);
        assert!(p0[0] > 200 && p0[1] < 60 && p0[2] < 60, "got {p0:?}");
        let p1 = rd.frame(1).unwrap().pixel(8, 8);
        assert!(p1[0] < 60 && p1[2] > 190, "got {p1:?}");
    }

    #[test]
    fn rejects_short_frame_count() {
        let mut wr =
            MjpegAviWriter::new_with_audio(Cursor::new(Vec::new()), 8, 8, 10.0, 2, None).unwrap();
        let j = jpeg_encode::encode(&solid(8, 8, [0, 0, 0, 255]), 80).unwrap();
        wr.add_frame(&j).unwrap();
        assert!(wr.finish().is_err());
    }
}
