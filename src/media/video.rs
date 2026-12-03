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
    /// source holds the final picture instead of failing.
    pub fn frame(&self, index: usize) -> Result<Image> {
        match self {
            Video::Avi(a) => {
                if a.is_empty() {
                    return Err(LogicError::new("E_MEDIA", "AVI has no frames"));
                }
                a.frame(index.min(a.len() - 1))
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
