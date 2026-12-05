//! Moving-picture sources: uncompressed AVI and animated GIF.
//!
//! A `Video` is opened once per render and asked for a frame index. AVI frames
//! are decoded on demand from the file bytes; GIF frames are decoded up front
//! (the format has no random access). Anything else is an explicit `E_MEDIA`.

use super::avi_reader::AviReader;
use super::gif::{self, Gif};
use super::png::Image;
use crate::util::{LogicError, Result};
use std::path::Path;

pub enum Video {
    Avi(AviReader),
    Gif(Gif),
}

#[allow(dead_code)]
pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub frames: usize,
    pub format: &'static str,
}

impl Video {
    pub fn open(path: &Path) -> Result<Video> {
        let head = std::fs::read(path)
            .map_err(|e| LogicError::new("E_MEDIA", format!("cannot read {}: {}", path.display(), e)))?;
        if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"AVI " {
            return Ok(Video::Avi(AviReader::parse(head)?));
        }
        if head.len() >= 6 && (&head[..6] == b"GIF87a" || &head[..6] == b"GIF89a") {
            let g = gif::decode(&head)?;
            return Ok(Video::Gif(g));
        }
        Err(LogicError::new(
            "E_MEDIA",
            format!(
                "{} is not a decodable video (uncompressed AVI or GIF today)",
                path.display()
            ),
        ))
    }

    pub fn info(&self) -> VideoInfo {
        match self {
            Video::Avi(a) => VideoInfo {
                width: a.width,
                height: a.height,
                fps: a.fps,
                frames: a.len(),
                format: "avi",
            },
            Video::Gif(g) => VideoInfo {
                width: g.width,
                height: g.height,
                fps: g.fps(),
                frames: g.frames.len(),
                format: "gif",
            },
        }
    }

    /// Frame at `index`, clamped to the last frame so a clip that outlives its
    /// source holds the final picture instead of failing. Frames are shared so
    /// stored GIF frames cost a refcount rather than a full copy.
    pub fn frame(&self, index: usize) -> Result<std::sync::Arc<Image>> {
        match self {
            Video::Avi(a) => {
                if a.is_empty() {
                    return Err(LogicError::new("E_MEDIA", "AVI has no frames"));
                }
                Ok(std::sync::Arc::new(a.frame(index.min(a.len() - 1))?))
            }
            Video::Gif(g) => {
                if g.frames.is_empty() {
                    return Err(LogicError::new("E_MEDIA", "GIF has no frames"));
                }
                Ok(g.frames[index.min(g.frames.len() - 1)].image.clone())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::avi::AviWriter;
    use crate::media::gif;

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "le-video-{}-{}",
            std::process::id(),
            crate::util::short_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    fn riff_chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(id);
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(body);
        if body.len() % 2 == 1 {
            out.push(0);
        }
        out
    }

    fn list(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut inner = Vec::new();
        inner.extend_from_slice(kind);
        inner.extend_from_slice(body);
        riff_chunk(b"LIST", &inner)
    }

    /// Wrap raw JPEG bytes as a one-frame MJPG AVI (the layout cameras write).
    fn mjpeg_avi(jpeg: &[u8], w: u32, h: u32, fps: u32) -> Vec<u8> {
        let mut avih = vec![0u8; 56];
        avih[0..4].copy_from_slice(&(1_000_000 / fps).to_le_bytes());
        avih[16..20].copy_from_slice(&1u32.to_le_bytes());
        avih[32..36].copy_from_slice(&w.to_le_bytes());
        avih[36..40].copy_from_slice(&h.to_le_bytes());

        let mut strh = vec![0u8; 56];
        strh[0..4].copy_from_slice(b"vids");
        strh[4..8].copy_from_slice(b"MJPG");
        strh[20..24].copy_from_slice(&1u32.to_le_bytes());
        strh[24..28].copy_from_slice(&fps.to_le_bytes());
        strh[32..36].copy_from_slice(&1u32.to_le_bytes());

        let mut strf = vec![0u8; 40];
        strf[0..4].copy_from_slice(&40u32.to_le_bytes());
        strf[4..8].copy_from_slice(&(w as i32).to_le_bytes());
        strf[8..12].copy_from_slice(&(h as i32).to_le_bytes());
        strf[12..14].copy_from_slice(&1u16.to_le_bytes());
        strf[14..16].copy_from_slice(&24u16.to_le_bytes());
        strf[16..20].copy_from_slice(b"MJPG");

        let mut hdrl = Vec::new();
        hdrl.extend_from_slice(&riff_chunk(b"avih", &avih));
        hdrl.extend_from_slice(&list(
            b"strl",
            &[riff_chunk(b"strh", &strh), riff_chunk(b"strf", &strf)].concat(),
        ));

        let mut movi = Vec::new();
        movi.extend_from_slice(&riff_chunk(b"00dc", jpeg));

        let mut body = Vec::new();
        body.extend_from_slice(b"AVI ");
        body.extend_from_slice(&list(b"hdrl", &hdrl));
        body.extend_from_slice(&list(b"movi", &movi));

        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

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
    fn decodes_mjpeg_avi() {
        // One 16x16 solid-red baseline JPEG, wrapped as a single-frame MJPG AVI.
        let jpeg = b64("/9j/4AAQSkZJRgABAgAAAQABAAD//gAQTGF2YzYzLjI0LjEwMAD/2wBDAAgGBgcGBwgICAgICAkJCQoKCgkJCQkKCgoKCgoMDAwKCgoKCgoKDAwMDA0ODQ0NDA0ODg8PDxISEREVFRUZGR//xABNAAEBAAAAAAAAAAAAAAAAAAAABgEBAQEAAAAAAAAAAAAAAAAAAAYHEAEAAAAAAAAAAAAAAAAAAAAAEQEAAAAAAAAAAAAAAAAAAAAA/8AAEQgAEAAQAwESAAISAAMSAP/aAAwDAQACEQMRAD8AixJjfwAB/9k=");
        let avi = mjpeg_avi(&jpeg, 16, 16, 10);
        let path = temp("m.avi");
        std::fs::write(&path, &avi).unwrap();
        let v = Video::open(&path).unwrap();
        assert_eq!(v.info().format, "avi");
        assert_eq!((v.info().width, v.info().height), (16, 16));
        let px = v.frame(0).unwrap().pixel(8, 8);
        assert!(px[0] > 250 && px[1] < 5 && px[2] < 5, "got {:?}", px);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn opens_avi_and_gif() {
        let mut w = AviWriter::new(Vec::new(), 2, 2, 6.0, 2).unwrap();
        w.add_frame(&Image::filled(2, 2, [1, 2, 3, 255])).unwrap();
        w.add_frame(&Image::filled(2, 2, [4, 5, 6, 255])).unwrap();
        let avi = temp("a.avi");
        std::fs::write(&avi, w.finish().unwrap()).unwrap();
        let v = Video::open(&avi).unwrap();
        assert_eq!(v.info().format, "avi");
        assert_eq!(v.frame(1).unwrap().pixel(0, 0), [4, 5, 6, 255]);

        let gif_path = temp("b.gif");
        let data = gif::encode(
            &[
                Image::filled(2, 2, [9, 8, 7, 255]),
                Image::filled(2, 2, [6, 5, 4, 255]),
            ],
            10.0,
            true,
        )
        .unwrap();
        std::fs::write(&gif_path, data).unwrap();
        let v = Video::open(&gif_path).unwrap();
        assert_eq!(v.info().format, "gif");
        assert_eq!(v.frame(5).unwrap().pixel(1, 1), [6, 5, 4, 255]);
        let _ = std::fs::remove_dir_all(avi.parent().unwrap());
    }

    #[test]
    fn rejects_unknown() {
        let p = temp("x.mp4");
        std::fs::write(&p, b"not a video").unwrap();
        assert!(Video::open(&p).is_err());
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }
}
