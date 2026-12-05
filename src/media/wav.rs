//! WAV (RIFF/WAVE) decode and 16-bit PCM encode.
//!
//! Decodes PCM 8/16/24/32-bit integer, IEEE float 32/64, and
//! WAVE_FORMAT_EXTENSIBLE wrappers. Unknown chunks are skipped. Output is
//! always canonical little-endian 16-bit PCM, which every player accepts.

use crate::util::{LogicError, Result};

#[derive(Clone, Debug, PartialEq)]
pub struct Audio {
    pub sample_rate: u32,
    pub channels: u16,
    /// Interleaved samples in -1.0..1.0.
    pub samples: Vec<f32>,
}

impl Audio {
    pub fn frames(&self) -> usize {
        if self.channels == 0 {
            0
        } else {
            self.samples.len() / self.channels as usize
        }
    }
    pub fn duration(&self) -> f64 {
        if self.sample_rate == 0 {
            0.0
        } else {
            self.frames() as f64 / self.sample_rate as f64
        }
    }
    pub fn sample(&self, frame: usize, channel: usize) -> f32 {
        let idx = frame * self.channels as usize + channel;
        self.samples.get(idx).copied().unwrap_or(0.0)
    }
}

pub fn decode(data: &[u8]) -> Result<Audio> {
    if data.len() < 12 || &data[..4] != b"RIFF" || &data[8..12] != b"WAVE" {
        return Err(LogicError::new("E_MEDIA", "not a WAV file"));
    }
    let mut fmt: Option<(u16, u16, u32, u16, u16)> = None; // format, channels, rate, bits, block_align
    let mut payload: Option<&[u8]> = None;
    let mut pos = 12;
    while pos + 8 <= data.len() {
        let id = &data[pos..pos + 4];
        let len = u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
            as usize;
        let body_start = pos + 8;
        let body_end = body_start
            .checked_add(len)
            .filter(|e| *e <= data.len())
            .ok_or_else(|| LogicError::invalid("WAV chunk truncated"))?;
        let body = &data[body_start..body_end];
        match id {
            b"fmt " => {
                if len < 16 {
                    return Err(LogicError::invalid("short WAV fmt chunk"));
                }
                let mut format = u16::from_le_bytes([body[0], body[1]]);
                let channels = u16::from_le_bytes([body[2], body[3]]);
                let rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
                let block_align = u16::from_le_bytes([body[12], body[13]]);
                let bits = u16::from_le_bytes([body[14], body[15]]);
                if format == 0xFFFE && len >= 40 {
                    // WAVE_FORMAT_EXTENSIBLE: the real format is the first two
                    // bytes of the sub-format GUID.
                    format = u16::from_le_bytes([body[24], body[25]]);
                }
                fmt = Some((format, channels, rate, bits, block_align));
            }
            b"data" => payload = Some(body),
            _ => {}
        }
        pos = body_end + (len & 1);
    }
    let (format, channels, rate, bits, block_align) =
        fmt.ok_or_else(|| LogicError::invalid("WAV has no fmt chunk"))?;
    let data = payload.ok_or_else(|| LogicError::invalid("WAV has no data chunk"))?;
    if channels == 0 || rate == 0 || bits == 0 {
        return Err(LogicError::invalid("bad WAV format fields"));
    }
    let bytes = (bits as usize + 7) / 8;
    let frame_bytes = bytes * channels as usize;
    if frame_bytes == 0 {
        return Err(LogicError::invalid("bad WAV block size"));
    }
    if block_align != 0 && block_align as usize != frame_bytes {
        // Some encoders pad; trust the tighter computed size.
    }
    if data.len() < frame_bytes {
        return Err(LogicError::invalid("WAV data too short"));
    }
    let frames = data.len() / frame_bytes;
    let mut samples = Vec::with_capacity(frames * channels as usize);
    for f in 0..frames {
        for c in 0..channels as usize {
            let at = f * frame_bytes + c * bytes;
            let v = match (format, bits) {
                (1, 8) => (data[at] as f32 - 128.0) / 128.0,
                (1, 16) => {
                    i16::from_le_bytes([data[at], data[at + 1]]) as f32 / 32768.0
                }
                (1, 24) => {
                    let raw = ((data[at + 2] as i32) << 16)
                        | ((data[at + 1] as i32) << 8)
                        | data[at] as i32;
                    let signed = (raw << 8) >> 8;
                    signed as f32 / 8_388_608.0
                }
                (1, 32) => {
                    i32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
                        as f32
                        / 2_147_483_648.0
                }
                (3, 32) => f32::from_le_bytes([
                    data[at],
                    data[at + 1],
                    data[at + 2],
                    data[at + 3],
                ]),
                (3, 64) => {
                    f64::from_le_bytes([
                        data[at],
                        data[at + 1],
                        data[at + 2],
                        data[at + 3],
                        data[at + 4],
                        data[at + 5],
                        data[at + 6],
                        data[at + 7],
                    ]) as f32
                }
                _ => {
                    return Err(LogicError::new(
                        "E_MEDIA",
                        format!("unsupported WAV encoding (format {}, {} bits)", format, bits),
                    ))
                }
            };
            // A malformed float stream can carry NaN/Inf; a non-finite sample
            // must not poison the mix, so treat it as silence.
            samples.push(if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 });
        }
    }
    Ok(Audio {
        sample_rate: rate,
        channels,
        samples,
    })
}

pub fn encode(audio: &Audio) -> Vec<u8> {
    let channels = audio.channels.max(1);
    let frames = audio.frames();
    let data_bytes = frames * channels as usize * 2;
    let mut out = Vec::with_capacity(44 + data_bytes);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_bytes as u32).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&audio.sample_rate.to_le_bytes());
    out.extend_from_slice(&(audio.sample_rate * channels as u32 * 2).to_le_bytes());
    out.extend_from_slice(&(channels * 2).to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data_bytes as u32).to_le_bytes());
    for frame in 0..frames {
        for c in 0..channels as usize {
            let v = audio.sample(frame, c);
            let s = (v.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            out.extend_from_slice(&s.to_le_bytes());
        }
    }
    out
}

/// Convert to a target channel count and sample rate with linear interpolation.
pub fn convert(audio: &Audio, rate: u32, channels: u16) -> Audio {
    if audio.sample_rate == rate && audio.channels == channels {
        return audio.clone();
    }
    let in_frames = audio.frames();
    let out_frames = ((in_frames as f64) * rate as f64 / audio.sample_rate.max(1) as f64).ceil()
        as usize;
    let mut samples = Vec::with_capacity(out_frames * channels as usize);
    for f in 0..out_frames {
        let src_pos = f as f64 * audio.sample_rate as f64 / rate as f64;
        let i0 = src_pos.floor() as usize;
        let i1 = (i0 + 1).min(in_frames.saturating_sub(1));
        let frac = (src_pos - i0 as f64) as f32;
        for c in 0..channels as usize {
            let ch = if channels == 1 {
                0
            } else {
                c.min(audio.channels.saturating_sub(1) as usize)
            };
            let a = audio.sample(i0.min(in_frames.saturating_sub(1)), ch);
            let b = audio.sample(i1, ch);
            samples.push(a + (b - a) * frac);
        }
    }
    Audio {
        sample_rate: rate,
        channels,
        samples,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(rate: u32, channels: u16, frames: usize, hz: f64) -> Audio {
        let mut samples = Vec::new();
        for f in 0..frames {
            let v = (2.0 * std::f64::consts::PI * hz * f as f64 / rate as f64).sin() as f32 * 0.5;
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
    fn float_samples_are_finite() {
        // Minimal IEEE-float mono WAV with NaN, +Inf, -Inf and 0.5.
        let mut data = Vec::new();
        data.extend_from_slice(b"RIFF");
        let payload_len = 4 * 4usize;
        data.extend_from_slice(&((36 + payload_len) as u32).to_le_bytes());
        data.extend_from_slice(b"WAVEfmt ");
        data.extend_from_slice(&16u32.to_le_bytes());
        data.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
        data.extend_from_slice(&1u16.to_le_bytes()); // mono
        data.extend_from_slice(&8000u32.to_le_bytes());
        data.extend_from_slice(&(8000u32 * 4).to_le_bytes());
        data.extend_from_slice(&4u16.to_le_bytes());
        data.extend_from_slice(&32u16.to_le_bytes());
        data.extend_from_slice(b"data");
        data.extend_from_slice(&(payload_len as u32).to_le_bytes());
        data.extend_from_slice(&f32::NAN.to_le_bytes());
        data.extend_from_slice(&f32::INFINITY.to_le_bytes());
        data.extend_from_slice(&f32::NEG_INFINITY.to_le_bytes());
        data.extend_from_slice(&0.5f32.to_le_bytes());
        let audio = decode(&data).unwrap();
        assert_eq!(audio.frames(), 4);
        assert!(audio.samples.iter().all(|v| v.is_finite()));
        assert_eq!(audio.samples[3], 0.5);
    }

    #[test]
    fn roundtrip_pcm16() {
        let a = tone(44100, 2, 1000, 440.0);
        let bytes = encode(&a);
        let back = decode(&bytes).unwrap();
        assert_eq!(back.sample_rate, 44100);
        assert_eq!(back.channels, 2);
        assert_eq!(back.frames(), 1000);
        for i in 0..1000 {
            assert!((back.sample(i, 0) - a.sample(i, 0)).abs() < 0.001);
        }
    }

    #[test]
    fn decodes_24bit_mono() {
        let mut data = b"RIFF\x2a\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\x40\x1f\x00\x00\x80\x3e\x00\x00\x03\x00\x18\x00data\x06\x00\x00\x00".to_vec();
        data.extend_from_slice(&[0, 0, 0x40, 0, 0, 0xC0]); // +0.5, -0.5
        let a = decode(&data).unwrap();
        assert_eq!(a.channels, 1);
        assert_eq!(a.frames(), 2);
        assert!((a.sample(0, 0) - 0.5).abs() < 0.001);
    }

    #[test]
    fn convert_rate_and_channels() {
        let a = tone(8000, 1, 800, 100.0);
        let b = convert(&a, 48000, 2);
        assert_eq!(b.sample_rate, 48000);
        assert_eq!(b.channels, 2);
        assert_eq!(b.frames(), 4800);
        assert!((b.sample(0, 0) - a.sample(0, 0)).abs() < 0.001);
    }

    #[test]
    fn rejects_junk() {
        assert!(decode(b"RIFFxxxxWAVE").is_err());
        assert!(decode(b"not a wav at all").is_err());
    }
}
