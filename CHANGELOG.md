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
- Decoders reject empty or absurd canvases (more than 100 MP) before
  allocating, with checked stride/size math; a malformed PNG/BMP/PNM/GIF/AVI
  header can no longer request an unbounded allocation.
- The frame cache key carries a fingerprint of timeline, transitions,
  background, size, fps, range start and fit, and sequence output writes a
  sidecar stamp. Frames from a different edit are never adopted as if they
  belonged to this render.
- Checkpoint names and job ids are validated before touching the filesystem,
  so `..` or path separators cannot escape `.logic-edit/`.
- JSON strings decode one UTF-8 character at a time (long strings are linear
  instead of O(n^2)); an invalid low surrogate is rejected instead of being
  wrapped into a bogus scalar.
- A negative AVI `strf` height (top-down rows) survives the `avih` fallback, so
  top-down uncompressed AVI imports upright.
- `trim` re-normalizes transitions, so shrinking a clip cannot leave an
  over-long transition that makes `save` fail.
- A failed frame preparation no longer leaves a truncated AVI at the output
  path; the target is created only after the frames are ready.
- WAV and AVI audio honour `--range` via a range-aware mixer, which also avoids
  mixing an hour of audio to cut five seconds.
- `jobs resume` and `--force` reuse intact frames from the fingerprint-matched
  cache instead of re-rendering them; the journal marks every finished step and
  fails the remaining steps on error, never leaving one stuck in `running`.
- APNG/AVI/GIF encode to a temporary sibling and rename only after a clean
  flush, so a failed or interrupted encode never truncates an existing output.
- A single render is capped at 10 million frames, so a corrupt duration/fps
  cannot build a multi-billion-entry frame path vector.
- `--out frames/frame_%06d.png` (and other `%0Nd` tokens) is recognised as a
  PNG sequence. Previously only `%d` was detected, so `%06d` was treated as one
  still and a nested `%06d.png/` directory was created.
- `add --duration` accepts `mm:ss` as its error message always promised, and
  `--in` rejects negative or non-finite values.
- `audio add --mute` mutes the track that was just inserted (not an earlier
  track that happens to use the same file); `--track` rejects non-integers and
  `audio volume|pan 0` is rejected instead of editing track 1.
- `--time` is rejected for animation/WAV targets and `--range` for a single
  still, instead of being silently ignored.
- JPEG marker parsing bounds-checks DRI, SOF component tables, the APP14 Adobe
  marker and the SOS scan header before indexing. A truncated or corrupt JPEG
  no longer panics with an out-of-bounds index (found by a truncation sweep).
- Added a decoder robustness test that truncates and appends garbage to valid
  PNG/JPEG/BMP/PNM/GIF/WAV/AVI files at every byte, so malformed media always
  returns an error instead of aborting the process.
- GIF video frames are stored and handed to the compositor as `Arc<Image>`, and
  each worker keeps the last decoded video frame. A low-fps source on a
  high-fps timeline (or a held frame) no longer copies or re-decodes the same
  picture for every output frame.
- IEEE-float WAV decoding replaces NaN/Inf samples with silence, so one bad
  source sample cannot poison the whole mix or the encoded output.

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
