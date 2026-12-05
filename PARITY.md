# PARITY.md — honest feature status

This file exists so an agent (or a person) never has to guess whether a feature
is real. It compares the native Rust engine with the JavaScript Logic Edit and
with the two common desktop NLEs people benchmark against (Premiere Pro,
DaVinci Resolve).

Legend

- **yes** — implemented and covered by tests.
- **partial** — works for the stated subset; the rest errors clearly.
- **no** — not implemented; the tool reports an error instead of producing a
  broken result.
- **n/a** — intentionally outside a headless CLI editor.

The project rule is stronger than the matrix: when something is **no**, the
command must fail with `E_MEDIA` or `E_FORMAT` and name the gap. Silence,
guessing or a corrupt output file is a bug.

## 1. Timeline and project editing

| Feature | Rust | JS Logic Edit | Premiere / Resolve | Notes |
|---|---|---|---|---|
| Project size/fps/background | yes | yes | yes | `project.json` v1 shared with JS |
| Append colour/still/video clips | yes | yes | yes | `add` |
| Remove / move / trim / split | yes | yes | yes | timeline-local units |
| Source in-point and speed | yes | yes | yes | `--in`, `--speed` |
| Undo / redo / history | yes | yes | yes | snapshot history in `.logic-edit/` |
| Named checkpoints | yes | yes | yes | `checkpoint` / `restore` |
| Markers | yes | yes | yes | add/list |
| Multi-track video | no | partial | yes | single video track + audio overlays |
| Nested sequences / compound clips | no | no | yes | — |
| Transitions (crossfade, wipe) | yes | yes | yes | 16 native types; no ffmpeg xfade |
| Clip effects / filters | partial | yes | yes | native grade: brightness/contrast/saturation/gamma/hue/temp/tint; curves/CDL rejected |
| Text / titles | no | partial | yes | — |
| Masks / tracking / keying | no | no | yes | — |
| Colour management / LUT pipeline | no | no | yes | — |

## 2. Compositing and animation

| Feature | Rust | JS Logic Edit | Premiere / Resolve | Notes |
|---|---|---|---|---|
| Fit contain / cover / stretch | yes | yes | yes | default `contain` |
| Position / scale / opacity / rotate | yes | yes | yes | per clip |
| Keyframes, linear interpolation | yes | yes | yes | opacity/position/scale/rotate |
| Easing / bezier keyframes | partial | no | yes | linear, smoothstep and hold; no bezier |
| Blend modes | no | partial | yes | normal over only |
| Speed ramps / time remap curves | no | no | yes | constant speed only |
| GPU compositing | no | n/a | yes | `--gpu` is recorded, no path |
| Parallel frame rendering | no | n/a | yes | deterministic, sequential |

## 3. Media decode

| Container / codec | Rust | JS Logic Edit | Notes |
|---|---|---|---|
| PNG (8/16-bit, palette, alpha) | yes | via browser/ffmpeg | non-interlaced |
| BMP (24/32-bit, 8-bit palette) | yes | via browser/ffmpeg | |
| PNM P2/P3/P5/P6 | yes | no | 8/16-bit |
| JPEG baseline + progressive | yes | via browser | 4:4:4 / 4:2:2 / 4:2:0 / 4:1:1 |
| GIF 87a/89a (LZW, interlace) | yes | yes | |
| WAV PCM/float/extensible | yes | yes | resampled to 48 kHz stereo |
| AVI uncompressed RGB | yes | yes | 24/32-bit |
| AVI MJPEG | yes | yes | `MJPG`/`mjpg` fourcc |
| APNG | partial | partial | first frame via the PNG decoder; no animation |
| MP4 / MOV / MKV / WebM | no | ffmpeg | `E_MEDIA` |
| H.264 / HEVC / VP9 / AV1 | no | ffmpeg | `E_MEDIA` |
| MP3 / AAC / FLAC / OGG | no | ffmpeg | `E_MEDIA` |
| 12-bit / arithmetic-coded JPEG | no | libjpeg | `E_MEDIA` |

## 4. Audio

| Feature | Rust | JS Logic Edit | Premiere / Resolve | Notes |
|---|---|---|---|---|
| WAV beds, trim, volume, pan | yes | yes | yes | overlay mixer |
| Per-clip audio from video | no | partial | yes | embedded AVI audio chunks are ignored |
| Multiple audio tracks | yes | yes | yes | `track` field |
| Fades / keyframed gain | partial | yes | yes | linear fadeIn/fadeOut; no gain keyframes |
| EQ / compression / noise reduction | no | yes | yes | — |
| Sample-accurate sync / timecode | partial | yes | yes | 48 kHz stereo mixes at frame boundaries |
| Surround / 5.1 | no | no | yes | stereo only |

## 5. Export

| Target | Rust | JS Logic Edit | Notes |
|---|---|---|---|
| PNG / JPEG / BMP / PPM still | yes | yes | atomic write; JPEG is baseline 4:4:4 |
| PNG sequence | yes | yes | resumable |
| APNG | yes | yes | full-frame RGBA |
| GIF | yes | yes | 256-colour palette per frame |
| AVI RGB + PCM | yes | yes | self-contained container |
| AVI MJPEG | yes | ffmpeg | `--codec mjpeg`, baseline 4:4:4 |
| MP4 / MOV (H.264/HEVC) | no | ffmpeg | `E_FORMAT` |
| WebM (VP9) | no | ffmpeg | `E_FORMAT` |
| ProRes / DNxHD / MXF | no | ffmpeg | `E_FORMAT` |
| WAV master | yes | yes | 16-bit PCM |
| Image sequence with alpha | yes | yes | PNG sequence keeps alpha; AVI drops it |

## 6. Reliability and operations

| Feature | Rust | JS Logic Edit | Notes |
|---|---|---|---|
| No external binaries | yes | no | ffmpeg/ffprobe required by JS |
| Crash-safe render journal | yes | no | temp+rename JSON, PID/start-time liveness |
| Resume interrupted render | yes | no | reuses intact steps and frame cache |
| Configurable CPU/mem/nice/affinity | yes | no | `doctor`, `limits`, render flags |
| Hard memory cap | optional | no | `--mem` sets `RLIMIT_AS` |
| Deterministic output | yes | partial | fixed timestamps/rounding |
| JSON error contract | yes | yes | `{ok,error:{code,message}}` |
| Cross-platform | partial | yes | Linux/Android tested; no Windows-specific code |
| GUI / timeline UI | no | yes (browser) | this is a CLI engine |

## 7. What "full parity" would require

The user goal is parity with Premiere Pro and DaVinci Resolve. The remaining
work, in dependency order:

1. **Codec/container layer** — H.264 baseline→main decode, MP4 demux/remux,
   H.264 encode, then HEVC/VP9/AV1. AAC decode for MP4 audio.
2. **Rendering features** — transitions, effect graph, blend modes, masks,
   text, easing, speed ramps, colour management.
3. **Audio features** — per-clip audio decode/mix, fades, EQ/compression,
   timecode and sample-accurate scheduling.
4. **Interchange** — XML/EDL/OTIO import/export, ProRes/DNxHD deliverables.
5. **Throughput** — parallel frame workers and optional GPU paths (the limiter
   plan already reserves the shape).

Until those land, the engine deliberately refuses the unsupported operation. A
clear `E_MEDIA`/`E_FORMAT` is the contract; a plausible-looking broken file is
not.
