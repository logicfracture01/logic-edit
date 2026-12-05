# logic-edit (Rust)

A self-reliant non-linear video editor for the command line. **No ffmpeg, no
ffprobe, no external media binaries, no Rust crate dependencies.** The whole
media path — JSON, PNG, BMP, PNM, WAV, APNG, AVI, GIF, JPEG — is implemented in
this repository.

- Rust 2021, `std` only (94 unit tests at the time of writing)
- `project.json` schema compatible with the JavaScript Logic Edit
- Crash-safe job journal: interrupted renders are detected and can resume
- Built-in compute limiter: CPU affinity, niceness, worker count, optional
  address-space cap, CPU-time cap
- Agent-first docs in [`AGENT.md`](AGENT.md)

> Status: the native engine handles **stills, colour, audio beds, GIF, JPEG and
> moving video from uncompressed or MJPEG AVI and GIF**. H.264/HEVC/VP9 decode
> and encode are not in this build yet; `.mp4`/`.mov` outputs fail with
> `E_FORMAT` instead of writing a broken file. See [Media support](#media-support)
> and [Roadmap](#roadmap).

## Build

```sh
git clone https://github.com/logicfracture01/logic-edit
cd logic-edit
cargo build --release          # no network, no crates
./target/release/logic-edit --version
```

Prebuilt Android aarch64 binaries are under
[releases](https://github.com/logicfracture01/logic-edit/releases) (latest
`v0.0.2`, with a `.sha256`).

Install on your `PATH` if you like:

```sh
install -m755 target/release/logic-edit ~/.local/bin/logic-edit
```

Requirements: any Rust toolchain with edition 2021 support (Rust 1.70+). The
binary has no runtime dependencies. Tested on Android/Termux aarch64.

Run the tests:

```sh
cargo test
```

## Quick start

```sh
mkdir demo && cd demo
logic-edit init . --name demo --width 1280 --height 720 --fps 30

# 3 s red slate
logic-edit add --type color --color '#cc2222' --duration 3

# 4 s still, letterboxed (default fit=contain)
logic-edit add --src cover.png --type image --duration 4

# 2 s music bed starting at 2.5 s
logic-edit audio add music.wav --start 2.5 --volume 0.8 --pan 0

logic-edit info
logic-edit render --out cover.jpg     # still JPEG
logic-edit render --out out.apng      # animated PNG
logic-edit render --out out.gif       # GIF
logic-edit render --out out.avi       # uncompressed RGB AVI + PCM audio
logic-edit render --out out-mjpeg.avi --codec mjpeg  # MJPEG AVI, smaller
logic-edit render --out frames        # PNG sequence, resumable
logic-edit render --out mix.wav       # audio-only master
```

Everything prints JSON to stdout. Errors print a JSON envelope to stderr and
exit non-zero, so scripts never have to parse prose.

## Commands

### Project

| Command | Purpose |
|---|---|
| `init [dir]` | Create `project.json`. Flags: `--name --width --height --fps`. |
| `info` | Name, size, fps, duration, clip count. |
| `check` | Validate `project.json` and that every source path exists. |
| `list` | Rendered order with computed `start`/`end` per clip. |
| `metrics` | Seconds by clip type, frame count, pixels, marker count. |

### Timeline

| Command | Purpose |
|---|---|
| `add` | Append a clip. `--src <file> --type video\|image\|color --duration <t>`; colours via `--color '#rrggbb'`; `--label --index --in --speed --volume`. |
| `remove <id>` | Remove a clip (and transitions that referenced it). |
| `move <id> --to <n>` | Reorder. |
| `trim <id> --start <t> [--end <t>]` | Trim in timeline coordinates, keeping the source in-point aligned. |
| `split <id> --at <t>` | Split at an offset from the clip start. |
| `undo`, `redo`, `history` | Snapshot-based history in `.logic-edit/`. |
| `checkpoint <name>`, `checkpoints`, `restore <name>` | Named project states. |
| `marker add <t> --name <s>`, `marker list` | Timeline markers. |
| `transition <clip> [duration] [--type <name>]` | Overlap the next clip with a native blend. |
| `transition <clip> --off`, `transition --clear` | Remove one/all transitions. |
| `grade <clip> [--brightness …] [--off]` | Native colour grade on one clip. |

`<t>` accepts seconds (`2.5`), `mm:ss` (`1:30`) or `hh:mm:ss.mmm`.
`<clip>` is a clip id or a 1-based index.

### Transitions

A transition belongs to the clip before it and pulls the next clip back by
`duration` seconds, so the following clip starts earlier and total duration
shrinks by the overlap (maximum 90% of the shorter neighbour). Video clips keep
their own local time; audio overlays keep absolute timeline times.

```sh
logic-edit transition 1 0.5 --type fade       # clip 1 crossfades into clip 2
logic-edit transition 1 0.5 --type wipeleft   # hard vertical wipe
logic-edit transition 1 --off                 # back to a hard cut
logic-edit transition                         # list records + supported types
```

Supported types (anything else is `E_INVALID`, never a silent cut):

`fade`, `crossfade`, `dissolve`, `fadeblack`, `fadewhite`, `wipeleft`,
`wiperight`, `wipeup`, `wipedown`, `slideleft`, `slideright`, `slideup`,
`slidedown`, `circleopen`, `circleclose`, `zoomin`.

`wiperight`/`wipedown` reveal the incoming clip from the left/top edge;
`wipeleft`/`wipeup` reveal it from the right/bottom. `slideright`/`slideup`
slide the incoming clip in from the left/bottom. `zoomin` fades the incoming
clip in while shrinking it from 125% to 100%.

### Grading

`grade` stores a numeric `grade` object on the clip and applies it after the
layer is scaled, before opacity/blending. `1` is neutral for contrast,
saturation and gamma; `brightness` is additive in `-1..1`; `hue` is degrees;
`temperature`/`tint` are `-100..100`.

```sh
logic-edit grade 1 --brightness 0.05 --contrast 1.15 --saturation 1.2
logic-edit grade 1 --temperature 12 --tint -4 --shadows 0.1
logic-edit grade 1 --off
logic-edit grade 1                 # show the current grade
```

`shadows`/`highlights` use an approximate native lift/gain. `grade.curves` and
clip `cdl` are ffmpeg expression syntax and fail rendering with `E_INVALID`
instead of being ignored.

### Audio

Audio lives in `project.json` under `audioOverlays`; the timeline itself stays
video-only.

```sh
logic-edit audio add bed.wav --start 1.5 --in 0 --duration 20 \
    --volume 0.7 --pan -0.2 --track 2 [--mute]
logic-edit audio list
logic-edit audio rm 2
logic-edit audio volume 1 --volume 0.5
logic-edit audio pan 1 --pan 0.5
logic-edit audio fade 1 --in 1.5 --out 2   # linear ramps, seconds
logic-edit audio fade 1 --off
```

Only WAV input is decoded today (PCM 8/16/24/32, float32/64,
WAVE_FORMAT_EXTENSIBLE). Everything is resampled to 48 kHz stereo for mixing
and written back as 16-bit PCM. Overlay fades are linear and measured in seconds
from the overlay start/end; overlapping fades multiply. A peak guard scales a mix
down if summed tracks would clip.

### Render

```sh
logic-edit render --out <target> [--range a:b] [--time t] [--fit contain|cover|stretch]
                  [--force] [--progress] [--dry-run]
```

| Target | Result |
|---|---|
| `*.png`, `*.jpg`, `*.bmp`, `*.ppm` | One frame at `--time` (default 0). |
| `*.apng` | Animated PNG, full range. |
| `*.gif` | Animated GIF, full range (256-colour palette per frame). |
| `*.avi` | AVI + PCM audio if overlays exist; RGB24 by default, MJPEG with `--codec mjpeg`. |
| `*.wav` | Mixed audio master only. |
| `frames/` or `frames/%06d.png` | PNG sequence; intact frames are reused. |

- `--range a:b` measures timeline seconds from the start of the render.
- `--fit` only affects clips without their own transform scale.
- `--codec rgb|mjpeg` selects the `.avi` video encoding (`rgb` is the default;
  `mjpeg` is much smaller and decodes as baseline JPEG).
- `--force` overwrites an existing target.
- `--dry-run` prints the plan (frames, duration, limits, clips) and writes
  nothing.
- `--progress` prints percentage lines to stderr.
- `.mp4`, `.mov`, `.mkv`, `.webm` and compressed audio extensions fail with
  `E_FORMAT`; they need codecs this build does not have yet.

Container renders first write every frame as PNG under
`.logic-edit/frames/<key>/`, then encode the container and delete the cache.
If the process dies, re-running the same command (or `jobs resume`) reuses the
frames that survived. PNG sequences are resumable the same way without a cache.

### Jobs and recovery

Every render creates a job in `.logic-edit/jobs/<id>.json`. The journal write is
atomic (temp file + rename), so a crash leaves the old or the new record.

```sh
logic-edit jobs list        # also marks dead-PID jobs as interrupted
logic-edit jobs show <id>
logic-edit jobs resume <id> # re-runs a render; uses surviving frames
logic-edit jobs delete <id>
logic-edit jobs prune --keep 604800
```

A job is marked `interrupted` when its status is `running` but its PID is gone
or the PID was reused (guarded with `/proc/<pid>/stat` start time). `jobs
resume` reconstructs the render from the job plan and rebuilds the target from
the frame cache. Steps that declare an intact output file are adopted rather
than executed again.

### Compute limits

```sh
logic-edit doctor            # machine report + computed plan
logic-edit limits            # plan only
logic-edit render --out out.avi --cpu 50 --threads 2 --nice 15 --affinity 0-3
```

| Flag | Default | Effect |
|---|---|---|
| `--cpu <percent>` | 85 | Share of allowed CPUs used to size the worker count. |
| `--threads <n>` | auto | Hard cap on workers. |
| `--mem <size>` | auto | Hard `RLIMIT_AS` cap **only when set**; otherwise advisory. |
| `--nice <n>` | 10 | `setpriority` niceness, -20..19. |
| `--affinity <list>` | all allowed | `sched_setaffinity`, e.g. `0-3,6`. |
| `--gpu auto\|on\|off` | auto | Recorded in the plan; no GPU path yet. |
| `--cpu-time <s>` | none | `RLIMIT_CPU` seconds for the process. |

The plan reports workers, threads per worker, memory budget per worker, CPU
list, niceness and GPU intent. Environment fallbacks: `LOGIC_EDIT_CPU`,
`LOGIC_EDIT_THREADS`, `LOGIC_EDIT_MEM`, `LOGIC_EDIT_NICE`. Frame compositing and
PNG/JPEG encoding run on the planned workers (one frame per task, output order
fixed), so results are deterministic. Still images are decoded once and shared
between workers. On a 640x360, 120-frame test this cut a PNG sequence from
10.7 s to 2.3 s, MJPEG AVI from 11.0 s to 3.5 s and GIF from 15.4 s to 5.9 s
(8-core Android/Termux, 6 workers); `--threads 1` is honoured for low-RAM
machines.

Why the memory cap is opt-in: `RLIMIT_AS` limits virtual address space, which
on Android is already large before the first frame. A default cap caused
allocation failures at a few hundred kilobytes. Use `--mem` deliberately on
low-RAM machines; the engine also sizes its own buffers from the plan.

## Project format

`project.json` (version 1) is interchangeable with the JavaScript editor:

```json
{
  "version": 1,
  "name": "demo",
  "width": 1280,
  "height": 720,
  "fps": 30,
  "background": "#000000",
  "timeline": [
    {
      "id": "k3j9x0a2b1",
      "type": "image",
      "src": "media/cover.png",
      "label": "",
      "in": 0,
      "speed": 1,
      "volume": 1,
      "duration": 4,
      "transform": {
        "x": "center", "y": "center", "scale": 0.5, "opacity": 1,
        "rotate": 0,
        "keyframes": {
          "opacity": [{ "t": 0, "v": 0 }, { "t": 1, "v": 1 }]
        }
      }
    }
  ],
  "markers": [{ "id": "m1", "time": 2, "name": "beat" }],
  "audioOverlays": [
    { "src": "music.wav", "start": 0, "in": 0, "duration": 10,
      "volume": 0.8, "pan": 0, "track": 2 }
  ]
}
```

- Clip types: `video`, `image`, `color`.
- `type: video` decodes uncompressed RGB AVI, MJPEG AVI and GIF today. Other
  codecs (H.264/HEVC/VP9 in MP4/MOV/MKV/WebM) fail with `E_MEDIA`.
- Still clips accept PNG, BMP, PNM and JPEG (baseline and progressive).
- Sources are stored relative to the project directory when possible.
- Transforms: `x`/`y` accept pixels (`"120"`), percentages (`"50%"`) or names
  (`left`, `center`, `right`, `top`, `bottom`). `scale` accepts a number or
  `"150%"`. `opacity` is 0..1. `rotate` is degrees. Keyframes interpolate
  linearly over clip-local time; `transform.easing.<prop>` accepts `smooth`
  (smoothstep) or `hold` (step) as well.
- Unknown fields are preserved on save.
- Saves are atomic and mirrored to `.logic-edit/autosave.json`.

## State directory

```
.logic-edit/
  autosave.json         last successful save
  undo/  redo/          numbered history snapshots (max 50 in JS semantics)
  checkpoints/          named project snapshots
  jobs/<id>.json        render job journal (atomic writes)
  frames/<key>/         in-flight container frame cache (deleted on success)
```

Delete `.logic-edit/` to reset history and job state; `project.json` is the
source of truth.

## Media support

| Format | Decode | Encode |
|---|---|---|
| PNG | 8/16-bit gray, RGB, palette, gray+alpha, RGBA, all filters, non-interlaced | RGBA8 |
| BMP | 24/32-bit BI_RGB, 8-bit palette | 24-bit |
| PNM | P2/P3/P5/P6, 8/16-bit | P6 |
| JPEG | baseline + progressive, gray/YCbCr/RGB, 4:4:4/4:2:2/4:2:0/4:1:1, restarts | baseline 4:4:4 (quality 90) |
| GIF | 87a/89a, LZW, interlace, transparency, animation | 89a, 256-colour palette |
| WAV | PCM 8/16/24/32, float32/64, extensible | PCM16 |
| APNG | — | full-frame RGBA |
| AVI | uncompressed RGB (24/32-bit), MJPEG (`MJPG`/`mjpg`) | RGB24 + PCM16, two streams |
| MP4/MOV/MKV/WebM | — | — |
| MP3/AAC/FLAC/OGG | — | — |

Source formats are detected by content, not by extension. AVI files that use
another compression fourcc fail with `E_MEDIA` naming the codec; they are never
half-decoded.

## Architecture

```
src/main.rs       process entry, error envelope, exit codes
src/cli.rs        argument parsing, command dispatch, JSON shapes
src/json.rs       JSON parser/serializer (order-preserving, no serde)
src/project.rs    project model, validation, edits, history, checkpoints
src/journal.rs    crash-safe jobs, PID liveness, step adoption, resume
src/limits.rs     machine detection, plan calculation, syscall enforcement
src/audio.rs      overlay mixer, gain/pan/trim, peak guard
src/render.rs     clip lookup, compositor, frame caching, writers
src/media/        png, bmp, pnm, wav, apng, avi, gif, jpeg, shared Image/blend/fit
```

There is no build script, no `build.rs`, no C code and no vendored library.
`cargo build --offline` is enough.

## Error contract

All errors:

```json
{"ok": false, "error": {"code": "E_INVALID", "message": "..."}}
```

| Code | Meaning |
|---|---|
| `E_USAGE` | Bad flags/arguments (exit 2). |
| `E_INVALID` | Valid syntax, invalid value. |
| `E_NOT_FOUND` | Missing project, clip, job, checkpoint or file. |
| `E_CONFLICT` | Undo/redo empty, output already exists, job done. |
| `E_IO` | Filesystem failure. |
| `E_MEDIA` | Unsupported/missing media, decode failure, video codec not implemented. |
| `E_FORMAT` | Requested output codec/container not implemented. |

## Roadmap

1. MJPEG AVI encoding, then H.264 baseline decode/encode and MP4.
2. Transitions (crossfade, wipes) in the compositor.
3. Text, overlays and keyframed audio.
4. Per-clip audio from decoded video, mixing with overlays.
5. HEVC/VP9 and streaming containers.

See [`PARITY.md`](PARITY.md) for an honest feature-by-feature status against
Premiere Pro, DaVinci Resolve and the JavaScript Logic Edit, including what is
deliberately out of scope.

The goal is unchanged: a single static binary that edits and renders media with
no external executables, ever.

## License

MIT.
