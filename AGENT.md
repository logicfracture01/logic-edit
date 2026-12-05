# AGENT.md — logic-edit (Rust)

Machine-first operating guide. Read this before driving the tool. Everything
here is the current contract of version **0.0.2** (native engine, no ffmpeg, no
external binaries, no crates).

If you only need the short version:

```sh
cargo build --release
./target/release/logic-edit init work --width 1280 --height 720 --fps 30
cd work
logic-edit add --src photo.png --type image --duration 3
logic-edit render --out out.apng
```

## 1. Non-negotiable rules

1. Never call `ffmpeg`, `ffprobe`, ImageMagick or any external media tool.
   This build is self-reliant; use its own commands or report a capability gap.
2. Data commands print **one JSON document to stdout**. Do not scrape prose.
3. Errors print `{"ok":false,"error":{"code","message"}}` to **stderr**.
   Exit code is `1` for operational errors and `2` for usage errors.
4. `project.json` is the source of truth. `.logic-edit/` holds history, jobs and
   caches; deleting it is safe.
5. Pass absolute paths if your working directory may change. Stored sources are
   relativised to the project directory when possible.
6. Long renders: run with `--progress` and keep the job id. If the process is
   killed, run `jobs list` then `jobs resume <id>`.
7. Do not invent output formats. `.mp4`/`.mov`/`.mkv`/`.webm` are rejected with
   `E_FORMAT`; use `.png`/`.jpg`, `.apng`, `.gif`, `.avi`, a PNG sequence or `.wav`.
8. Compute limits are applied to the render process. `--mem` is the only hard
   memory cap; without it the value is advisory.

## 2. Build and verify

```sh
cargo build --release          # offline, no dependencies
cargo test                     # 75+ unit tests
./target/release/logic-edit --version
./target/release/logic-edit --json version
```

`--json version` returns:

```json
{"name":"logic-edit","version":"0.0.2","engine":"rust-native","ffmpeg":false}
```

No `build.rs`, no network, no C compiler needed.

## 3. Command surface

Global options accepted by any command:

```
--project <dir|project.json>   select project (default: search upward)
--json                        JSON output (already the default for data)
--cpu <percent>               default 85
--threads <n>                 worker cap
--mem <size>                  hard RLIMIT_AS, e.g. 512M (opt-in)
--nice <n>                    default 10
--affinity <list>             e.g. 0-3,6
--gpu auto|on|off             recorded; no GPU path yet
--cpu-time <seconds>          RLIMIT_CPU
--force                       overwrite render target
--progress                    progress lines on stderr
--dry-run                     plan only, no writes
```

### 3.1 Project

| Command | Output (stdout) |
|---|---|
| `init [dir] --name --width --height --fps` | project info object |
| `info` | `{project,dir,name,width,height,fps,duration,durationText,clips,version}` |
| `check` | `{ok,clips,missing[]}`; non-zero exit if `ok:false` |
| `list` | `{project,duration,clips[{index,id,type,label,src,start,duration,end}]}` |
| `metrics` | `{duration,videoSeconds,imageSeconds,colorSeconds,frames,pixels,markers}` |

Examples:

```sh
logic-edit init . --name demo --width 640 --height 360 --fps 24
logic-edit info
logic-edit list
logic-edit check
```

`init` refuses to overwrite an existing `project.json` (`E_CONFLICT`).

### 3.2 Timeline

| Command | Notes |
|---|---|
| `add --type color --color '#ff0000' --duration 3` | colour clip |
| `add --src a.png --type image --duration 4` | still clip |
| `add --src clip.avi --type video --duration 5` | moving clip (RGB/MJPEG AVI or GIF) |
| `add --src anim.gif --type video --duration 2` | animated GIF as moving clip |
| `add --src clip.mp4 --type video --duration 5` | accepted; render fails `E_MEDIA` (codec not implemented) |
| `add ... --index 1 --label intro --in 2 --speed 0.5 --volume 0.8` | full form |
| `remove <id>` | also drops transitions referencing it |
| `move <id> --to 0` | reorder |
| `trim <id> --start 1 --end 3` | timeline-local trim; adjusts source `in` by speed |
| `split <id> --at 2` | returns `{left,right}` ids |
| `undo` / `redo` | returns `{restored,clips}` |
| `history` | array of `{name,at}` |
| `checkpoint <name>` | `{checkpoint,file}` |
| `checkpoints` | array `{name,at}` |
| `restore <name>` | `{restored,clips}` |
| `marker add 1:30 --name beat` | `{id,time,name}` |
| `marker list` | array of markers |
| `transition 1 0.5 --type fade` | `{after,type,duration,total}`; clip id or 1-based index |
| `transition 1 --off` | `{transitions,types,removed}` |
| `transition` / `transition list` | `{transitions,types}` |
| `transition --clear` | `{transitions:[],types}` |
| `grade 1 --saturation 0` | `{clip,id,grade}`; see `grade --help`-style flags |
| `grade 1 --off` | `{id,grade:null}` |
| `grade 1` | `{clip,id,grade}` read-only |

Time syntax: `2.5`, `1:30`, `00:01:02.500`.

Every mutating command snapshots undo state first, writes atomically, and
mirrors `.logic-edit/autosave.json`.

### 3.3 Audio

```sh
logic-edit audio add bed.wav --start 1.5 --in 0 --duration 20 \
    --volume 0.7 --pan -0.2 --track 2 [--mute]
logic-edit audio list
logic-edit audio rm <n>          # 1-based
logic-edit audio volume <n> --volume 0.5
logic-edit audio pan <n> --pan 0.5
logic-edit audio fade <n> --in 1.5 --out 2 [--off]
```

`add` validates the file by decoding it. Only WAV is accepted today; errors are
`E_MEDIA`. Mixing always uses 48 kHz stereo, 16-bit PCM output. Overlapping
tracks are summed and peak-normalised only if they exceed 1.0.

### 3.4 Render

```
logic-edit render --out <target> [--range a:b] [--time t]
                  [--fit contain|cover|stretch] [--force] [--progress]
                  [--dry-run]
```

| Extension | Output | Frames source |
|---|---|---|
| `.png`, `.jpg`, `.bmp`, `.ppm` | one composited frame at `--time` | one |
| `.apng` | animated PNG | cached PNG frames → APNG |
| `.gif` | animated GIF | cached PNG frames → GIF |
| `.avi` | RGB24 or MJPEG video + PCM16 audio (`--codec rgb|mjpeg`) | cached PNG frames → AVI |
| `.wav` | 48 kHz stereo PCM16 mix | audio overlays only |
| dir / `%06d.png` | PNG sequence | direct, resumable |

Success output:

```json
{
  "output": "/abs/work/out.avi",
  "format": "avi",
  "frames": 300,
  "width": 1280,
  "height": 720,
  "fps": 30,
  "duration": 1.23,
  "seconds": 4.56,
  "bytes": 829440000,
  "limits": { "workers": 6, "threadsPerWorker": 1, "memLimit": 1234, "memEnforced": false, "nice": 10, "gpu": "auto", "cpus": [0,1,2,3,4,5,6,7], "cpuTime": null },
  "applied": { "ok": true, "affinity": {...}, "nice": {...}, "memory": {...} }
}
```

`--dry-run` returns `{project,output,width,height,fps,duration,frames,fit,limits,clips[]}` and writes nothing.

Rendering is **deterministic**: clip lookup uses the cumulative timeline, frame
times are `from + i/fps`, and frame 0 starts at 0. Rounding of seconds uses six
decimal places.

Fit and transforms:

- default fit is `contain` (letterbox with the project background).
- `cover` fills the canvas and crops.
- `stretch` ignores aspect ratio.
- `transform.scale` multiplies the fitted size.
- `transform.x/y` accept px, `%`, `left|center|right|top|bottom`.
- `transform.opacity` 0..1; `rotate` degrees.
- `transform.keyframes.<prop>` is `[{t,v},…]`, clip-local, clamped. Interpolation
  is linear unless `transform.easing.<prop>` is `smooth` (smoothstep) or `hold`
  (step, stays on the previous value until the next keyframe).

### 3.5 Jobs

```sh
logic-edit jobs list                 # {jobs:[summary],recovered:[id]}
logic-edit jobs show <id>            # full job record
logic-edit jobs resume <id>          # re-run a render from its plan
logic-edit jobs delete <id>
logic-edit jobs prune --keep 604800  # seconds
logic-edit jobs recover              # mark dead-PID running jobs interrupted
```

Job record shape:

```json
{
  "version": 1, "id": "abc123", "kind": "render",
  "status": "interrupted|pending|running|done|failed|skipped",
  "created": "2026-12-02T22:00:00.000Z", "updated": "...", "finished": "...",
  "pid": 1234, "pid_start": 987654, "attempts": 1,
  "plan": { "output": "/abs/out.apng", "width": 640, "height": 360,
            "fps": 30, "from": 0, "to": 3, "fit": "contain",
            "limits": {...} },
  "steps": [
    {"name":"frames","status":"done","attempts":1,"output":"...","adopted":false},
    {"name":"encode","status":"running","attempts":1},
    {"name":"finish","status":"pending","attempts":0}
  ],
  "result": null, "error": null
}
```

## 4. Crash recovery protocol

Use this whenever a render may have been killed (the host restarts sessions
often):

1. `logic-edit jobs list` — this first calls recovery. Any job whose status was
   `running` but whose PID is gone (or whose PID start time changed) becomes
   `interrupted`; its running steps become `interrupted` too.
2. `logic-edit jobs show <id>` — inspect `plan`, `steps`, and `error`.
3. `logic-edit jobs resume <id>` — only `render` jobs. It reconstructs the
   output path, range and fit from the plan, forces a rebuild of the target and
   reuses surviving frame files.
4. If the job is unsuitable, rerun the original `render` command with
   `--force`; frame caches still shorten the work.

What survives a kill:

| Output | Resume behaviour |
|---|---|
| PNG sequence | intact `NNNNNN.png` files are skipped |
| APNG / GIF / AVI | cached PNG frames under `.logic-edit/frames/<key>/` are reused; the container is rewritten |
| single PNG/BMP/PPM | atomic temp+rename; either old file or complete new file |
| WAV | atomic temp+rename; must remix |

Adoption rule: a step that declares `output` and that file exists non-empty (and
meets `min_bytes` if present) is marked `done` and not executed again.

Journal writes are temp-file + rename, so a crash cannot leave half a JSON
record. The job's PID is verified against `/proc/<pid>/stat` field 22 to avoid
adopting a recycled PID.

Never delete `.logic-edit/frames/` while a job is interrupted if you want resume
to be cheap; it is safe to delete if you accept a full rerender.

## 5. Compute limits

`logic-edit doctor` returns machine facts and the plan:

```json
{
  "cpusOnline": 8,
  "cpusAvailable": [0,1,2,3,4,5,6,7],
  "cpusAllowed": "0-7",
  "memTotal": 1856552960,
  "memAvailable": 1234567890,
  "load1": 2.5,
  "plan": {
    "cpus": [0,1,2,3,4,5,6,7], "workers": 6, "threadsPerWorker": 1,
    "memLimit": 987654321, "memPerWorker": 164609053,
    "memEnforced": false, "nice": 10, "gpu": "auto", "cpuTime": null
  },
  "notes": ["low memory: ..."]
}
```

Rules:

- `workers = floor(|cpus| * cpu% / 100)`, capped by `--threads`, at least 1.
- `threadsPerWorker = floor(|cpus| / workers)`, at least 1.
- memory budget is 80% of `MemAvailable`, capped below `MemTotal - 64 MiB`.
- `--mem` turns the budget into a real `RLIMIT_AS`; otherwise it is only a
  target that the engine may use for buffer sizing.
- `--nice` uses `setpriority`; `--affinity` uses `sched_setaffinity`.
- `--cpu-time` uses `RLIMIT_CPU`.
- Frame compositing and PNG/JPEG encoding use `workers` threads; output order is
  fixed and results are deterministic. Still images are decoded once and shared.
  `--threads 1` forces the sequential path.
- The report `applied.ok` is false if any syscall was denied; the render still
  proceeds. Surface that to the user.

Low-RAM (≤2 GB) recipe:

```sh
logic-edit render --out frames --cpu 50 --threads 1 --nice 15 --affinity 0-3 --progress
```

## 6. Project schema (v1)

```json
{
  "version": 1,
  "name": "demo",
  "width": 1280,
  "height": 720,
  "fps": 30,
  "background": "#000000",
  "timeline": [{
    "id": "a1b2c3d4e5",
    "type": "color|image|video",
    "src": "media/a.png",
    "label": "",
    "in": 0,
    "speed": 1,
    "volume": 1,
    "duration": 3.5,
    "transform": {
      "x": "center", "y": "center", "scale": 1, "opacity": 1, "rotate": 0,
      "keyframes": {"opacity": [{"t":0,"v":0},{"t":1,"v":1}]}
    }
  }],
  "markers": [{"id":"m1","time":2,"name":"beat"}],
  "audioOverlays": [{
    "src": "music.wav", "start": 0, "in": 0, "duration": 12,
    "volume": 0.8, "pan": 0, "fadeIn": 0, "fadeOut": 0, "track": 2, "label": "music.wav"
  }]
}
```

Validation (`check`, every save):

- `width`, `height`, `fps` are positive finite numbers.
- each clip has a non-empty `id`, `duration > 0`, known `type`.
- non-colour clips need a non-empty `src`.

Unknown fields are preserved.

`transitions` holds `{"after": "<clip id>", "type": "...", "duration": s}`.
A transition overlaps the following clip by `duration` (max 90% of the shorter
neighbour); `start` values, timeline duration and frame counts all account for
that overlap. Supported types: `fade`, `crossfade`, `dissolve`, `fadeblack`,
`fadewhite`, `wipeleft|right|up|down`, `slideleft|right|up|down`, `circleopen`,
`circleclose`, `zoomin`. Any other type fails rendering with `E_INVALID`, so an
old JS project never renders as a silent hard cut.

`grade` is a clip object: `{"brightness":0.1,"contrast":1.15,"saturation":1.2,
"gamma":1.0,"hue":0,"temperature":0,"tint":0,"shadows":0,"highlights":0}`.
It is applied to the finished layer before opacity. `curves` and `cdl` are
rejected at render time with `E_INVALID` because they carry ffmpeg expressions.

## 7. Recipes

### Photo slideshow with music

```sh
logic-edit init slides --width 1920 --height 1080 --fps 30 && cd slides
for f in ../photos/*.png; do
  logic-edit add --src "$f" --type image --duration 4 >/dev/null
done
logic-edit audio add ../music/bed.wav --volume 0.7 --duration 20 >/dev/null
logic-edit render --out slideshow.apng --progress
```

### Colour slate with fade-in

```sh
logic-edit add --type color --color '#101820' --duration 3 >/dev/null
ID=$(logic-edit list | sed -n 's/.*"id": "\([^"]*\)".*/\1/p' | head -1)
# use the API/JSON to edit transforms if needed; keyframes are supported in project.json
```

### Export a sub-range as frames, then hand off

```sh
logic-edit render --out frames --range 0:10 --progress
# frames/000001.png … are standard PNGs
```

### Audio-only deliverable

```sh
logic-edit render --out master.wav
```

### Recover after a killed render

```sh
logic-edit jobs list
logic-edit jobs show "$ID"
logic-edit jobs resume "$ID"
```

## 8. Capability matrix and error remedies

| Need | Status | If unavailable |
|---|---|---|
| Colour/image clips | full | — |
| PNG/BMP/PNM/JPEG stills | full decode; JPEG/PNG/BMP/PNM encode | — |
| GIF stills/animations | full decode + encode | `E_MEDIA` names the failure |
| WAV audio | full | `E_MEDIA` names the unsupported encoding |
| Audio fades | linear `fadeIn`/`fadeOut` (`audio fade`) | seconds from overlay start/end |
| APNG/GIF/AVI/WAV/sequence | full | — |
| RGB/MJPEG AVI and GIF video clips | full decode | `E_MEDIA` names the codec |
| MJPEG AVI encode | full (`--codec mjpeg`) | baseline 4:4:4 JPEG, quality 85 |
| Animations with H.264/VP9 | not yet | `E_FORMAT`; use `.apng`/`.gif`/`.avi` |
| Video decode (mp4/mov/mkv/webm) | not yet | `E_MEDIA`; transcode externally first |
| Transitions | native blend (`transition`) | 16 types; see `transition list` |
| Keyframe easing | linear / smooth / hold | `transform.easing.<prop>` |
| Clip grade | native (`grade`) | brightness/contrast/saturation/gamma/hue/temp/tint/shadows/highlights; curves/CDL rejected |
| Text/titles | not yet | `E_INVALID`; burn text outside the editor for now |

Error codes: `E_USAGE` (2), `E_INVALID`, `E_NOT_FOUND`, `E_CONFLICT`, `E_IO`,
`E_MEDIA`, `E_FORMAT` (all 1). Always print the envelope verbatim; do not
reinterpret the exit code as success. The full feature-by-feature status against
Premiere Pro, DaVinci Resolve and the JS editor is in `PARITY.md`.

## 9. Invariants for agents

- Do not edit `.logic-edit/jobs/*.json` by hand to fake progress; use commands.
- Do not write output into the project directory unless the user asked; frame
  caches live under `.logic-edit/`.
- Do not assume ffmpeg exists, even if it does on the host.
- Keep renders inside one project directory; `--project` selects it explicitly.
- After any mutating command, re-read `info` or `list` instead of caching ids.
- Treat stdout as JSON only. Warnings/progress belong on stderr.
- If a command fails with `E_MEDIA` or `E_FORMAT`, report the limitation and
  offer a supported alternative; never silently downgrade quality.

## 10. Verification checklist

```sh
cargo test
logic-edit --json version
logic-edit init /tmp/x --width 64 --height 36 --fps 10
cd /tmp/x
logic-edit add --type color --color '#3366ff' --duration 1
logic-edit render --out check.png --time 0.5
logic-edit render --out check.apng --range 0:0.5
logic-edit render --out check.avi --range 0:0.5
logic-edit render --out check.wav
logic-edit jobs list
```

Expected: exit 0, JSON reports with `frames > 0`, `jobs[].status == "done"`.

## 11. Version

`0.0.2` — native JPEG/MJPEG output, transitions, clip grade, keyframe easing
and audio fades on top of `0.0.1`, the first public native release. The JS Logic Edit (`logic-edit-js` repo)
is still the reference implementation for features not yet ported.
