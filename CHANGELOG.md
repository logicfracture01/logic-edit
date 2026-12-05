# Changelog

## Unreleased

### Rendering speed

- Frames composite and PNG/JPEG-encode in parallel on the limiter's worker
  plan (`--threads` caps it). Output order is fixed, still images are decoded
  once and shared, and `--threads 1` keeps the sequential path for low-RAM
  devices. Measured at 640x360/120 frames: PNG sequence 10.7 s -> 2.3 s, MJPEG
  AVI 11.0 s -> 3.5 s, GIF 15.4 s -> 5.9 s.
- Removed a full image clone per frame, scaled stills straight into the layer
  instead of a full-size intermediate, added a direct rectangle fill for colour
  clips and an allocation-free keyframe lookup. Transition overlap and timeline
  starts are computed in one pass instead of cloning the transition list per
  clip.

### Bug fixes

- `split` now moves a following transition onto the right half and splits
  `transform.keyframes` at the cut (shifted to the right half's local time, with
  a boundary value), instead of leaving an orphaned transition and duplicating
  keyframes onto both halves.
- `move`/`remove`/`add` prune transitions that no longer have a following clip,
  dedupe them and clamp durations after neighbour changes, so they cannot make
  `save` fail.
- `history` converts snapshot millisecond names to seconds, so `at` is a real
  ISO timestamp.
- `parse_time` rejects negative/empty/fractional non-final colon components.
- `validate` rejects duplicate clip ids and duplicate transitions after a clip.
- `parse_color` and `parse_size` reject non-ASCII input instead of panicking on
  a byte slice.
- Bilinear scaling is premultiplied, so transparent pixels no longer bleed
  coloured halos into opaque edges.
- `frame_intact` checks the PNG signature and trailing `IEND` chunk instead of
  reading the whole file, so a frame truncated by a crash is re-rendered.
- `render --time` with a non-finite value returns `E_INVALID` instead of
  drawing the background.

## 0.0.2 — 2026-12-05

- Native baseline JPEG encoder (4:4:4, quality 90) and `.jpg`/`.jpeg` still
  output. No external codec is used.
- Linear audio fades: `audio fade <n> --in <s> --out <s>` stores `fadeIn`/
  `fadeOut` on an overlay; the mixer ramps gain and supports `--off`.
- Keyframe easing: `transform.easing.<prop>` accepts `linear`, `smooth`
  (smoothstep) or `hold` (step). Unknown easing is rejected on load.
- Native clip grade (`grade <clip>`): brightness, contrast, saturation,
  gamma, hue, temperature, tint, shadows and highlights, applied before
  opacity. `grade.curves` and `cdl` fail with `E_INVALID` rather than being
  ignored.
- Native transitions: `transition <clip> [duration] --type <name>` overlaps the
  following clip. Types: fade/crossfade/dissolve, fadeblack/fadewhite,
  wipe*, slide*, circleopen/circleclose, zoomin. Overlaps shorten timeline
  duration and `start` values; unsupported types fail with `E_INVALID`.
- `render --codec mjpeg` writes MJPEG AVI (quality 85) with PCM audio. Sizes are
  patched on finish and interrupted renders resume from the frame cache.

## 0.0.1 — 2026-12-04

First public release of the self-reliant native engine.

### Editing

- `project.json` v1 (interchangeable with the JS Logic Edit), atomic saves,
  undo/redo, named checkpoints and markers.
- Timeline edits: add, remove, move, trim, split, source in-point and constant
  speed.
- Render plans for a single video track plus audio overlays.

### Media (all native)

- Still decode: PNG (8/16-bit, palette, alpha), BMP, PNM and JPEG (baseline and
  progressive, gray/YCbCr/RGB, 4:4:4/4:2:2/4:2:0/4:1:1).
- Video decode: uncompressed RGB AVI, MJPEG AVI and animated GIF.
- Audio decode: WAV PCM 8/16/24/32, float32/64 and WAVE_FORMAT_EXTENSIBLE,
  resampled to 48 kHz stereo.
- Encode: PNG/BMP/PPM stills, PNG sequences, APNG, GIF, RGB24 AVI with PCM16
  audio, and WAV masters.

### Rendering

- Fit contain/cover/stretch, position, scale, opacity, rotation and linear
  keyframes.
- Deterministic frame timing and atomic single-file outputs.
- Crash-safe render journal: PID + `/proc` start-time liveness, intact step
  adoption, frame caching and `jobs resume`.
- Compute plan and enforcement: affinity, niceness, worker sizing, optional
  `RLIMIT_AS` via `--mem`, and `RLIMIT_CPU`.

### Not yet

- H.264/HEVC/VP9/AV1 and MP4/MOV/MKV/WebM; MJPEG AVI encode.
- Transitions, effects, text, masks and blend modes.
- Per-clip audio from video; fades and audio effects.

See `PARITY.md` for the full matrix.
