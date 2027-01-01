# Vision

Image-source layer plus two agent-callable nodes that hand a *local* file to a
host tool. Neither node touches the network.

The agent still consumes images natively: the kernel downloads a batch's image
URLs and inlines them as `image_url` content parts
(`cordis_runtime::image_input`). That is why the old `vision_describe`
(OpenAI-compatible vision API) node is gone — and why no node downloads a URL.

## Nodes

| node | input | output |
| --- | --- | --- |
| `ocr_image` | `image`: local path (temp dir or `data/media/<sha256>`) | `{ok, image, text}` — `text` is the trimmed stdout of `tesseract <file> stdout -l chi_sim+eng` |
| `video_frames` | `video`: local path, `frames`: 1..16 (default 4) | `{ok, video, frames:[data/media/frame_<i>.png, …]}` via `ffmpeg` |

Behaviour worth knowing:

- A `http(s)://` value in either path slot is refused with `unsupported url`;
  these nodes never fetch anything.
- Missing file: `image not found: <path>` / `video not found: <path>` (checked
  before any external tool is spawned).
- `ocr_image` writes the bytes to a scratch file in the system temp directory,
  runs tesseract, and deletes the scratch file. Empty recognized text is
  **not** an error: `ok:true` with `text:""`.
- `video_frames` probes the duration from `ffmpeg -i` and samples each frame at
  the midpoint of an even slice of the clip; if the duration cannot be read it
  samples one frame per second from the start. Frames land in `data/media/`
  (override with `CORDIS_VISION_MEDIA_DIR`).
- Tool missing: `tesseract unavailable: …`; for `video_frames` every
  `ffmpeg -version` probe failure starts with `ffmpeg unavailable:` and then
  explains itself — the underlying OS error (or the exit status when the
  probe ran but failed), `Searched PATH=<the exact PATH value, or <unset>>`
  for the binary `ffmpeg`, and install hints
  (`apt-get install -y ffmpeg`, `dnf install -y ffmpeg`,
  `brew install ffmpeg`, plus a note that on Windows `ffmpeg.exe` must be on
  `%PATH%`). The `ffmpeg unavailable` prefix is stable, so matching on it keeps
  working.
- Failures keep the in-band envelope `{ok:false, node_id:"error", error}` — the
  same shape this plugin returned while it was node-less.

## Library API (unchanged, still covered by unit tests)

- SSRF-guarded HTTP download with a short-lived URL→bytes cache
- `read_local_image` — local reader restricted to the system temp directory and
  to `data/media` cache files (the gate `ocr_image` also goes through)
- `load_source` (exactly one of `url` / `path`)

## Safety

- Only http/https URLs allowed for the download helper
- Localhost and private IPs blocked
- Max image size: 20 MB
- Local paths must resolve under the system temp directory or a `data/media`
  cache directory; `..` is rejected before any filesystem work
- External tools are spawned with argv arrays (no shell), and only with a path
  this plugin already validated
