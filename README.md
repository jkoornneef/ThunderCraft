# ThunderCraft

<p align="center">
  <img src="docs/images/thundercraft-icon.png" width="180" alt="ThunderCraft app icon">
</p>

A photo viewer and manager for Windows, in the spirit of ACDSee 2020 —
folder browsing, a selection basket, and bulk operations — with
built-in face recognition and AI photo descriptions, an
OpenStreetMap view, and a time-progression timeline.

![ThunderCraft Manage view: folder tree, thumbnail grid, preview pane with an AI description, and the basket](docs/images/manage.jpg)

> **Windows users — please read this first (unsigned release).**
> ThunderCraft releases are **not code-signed**, so Windows Security
> (Microsoft Defender) may treat the app with suspicion. Two things
> can happen on first run: SmartScreen may warn that the app is from
> an unknown publisher (choose **More info → Run anyway**), and —
> more importantly — **Controlled Folder Access** (Windows Security →
> Ransomware protection) can block the app from writing to your
> personal folders: `Documents`, `Pictures`/`Photos`, `Desktop`,
> `Downloads`, and everything else under your user folder
> (`C:\Users\<your name>\…`). Viewing photos still works, but saving
> an edit, a crop, a rotation or a renamed copy into those folders
> will fail until you allow the app through: open **Windows
> Security → Ransomware protection → Allow an app through Controlled
> folder access** and add `thundercraft.exe`. You do **not** need to
> turn Defender off — allowing just this app is enough. (Folders
> outside your user profile, such as `D:\Photos`, are usually not
> affected.)

## Features

- **Safe photo sync** — Tools -> Sync Photos previews exact
  relative-path differences, edits and missing photos. Review mode
  never changes files; mirror mode requires explicit destructive
  confirmation and quarantines removals.
- **Exact duplicate discovery** — Tools -> Find Duplicates groups
  full-file SHA-256 matches. It deliberately does not infer backup
  intent from names or timestamps, and no removal is selected by
  default.
- **PDF viewing, built in** — PDFs appear in the folder grid with a
  page-1 thumbnail and preview. The big View supports multipage
  navigation with Page Up/Page Down or on-screen buttons, password
  prompts, and zoom that re-renders pages for sharp text. Rendering
  is handled entirely in Rust by Hayro, with no external PDF engine
  or native DLL required. PDFs remain separate from photo edits;
  forms and links are not interactive.

- **Face recognition (People tab)** — everything stays on your
  computer. Faces are fingerprinted once and stored in a local
  `faces.db`; teach people by naming face boxes, review suggestions
  (never auto-confirmed), group unknowns in Discover mode, and track
  children growing up with dated eras (Infant, Child, Teen…).
  Confirmed names can optionally be written back to XMP sidecars.
  See the [app README](app/README.md#face-recognition-people) for details.
  ![Face recognition: named face rectangles in the big photo view](docs/images/facerec1.jpg)

  The **People** page maintains the known-face database, including
  names and their photos.
  ![Face recognition: People list for maintaining known faces](docs/images/facerec2.jpg)
- **Map view** — real OpenStreetMap tiles with clustered pins exactly
  where each photo's GPS was recorded (photos without GPS are not
  shown on the map). Scope the map to your selection, your basket, or the
  whole folder, then jump back into View or send the basket to the
  timeline.
  ![Map view: clustered photo pins on OpenStreetMap tiles](docs/images/map.jpg)
- **Timeline** — a time-progression scrubber that walks your photos
  in taken-date order; drag along the timeline, click a thumbnail to
  select, double-click to view, or press Play.
  ![Timeline view: photos arranged along a time-progression axis](docs/images/timeline.jpg)
- **Crop and straighten** — crop photos in the big view with adjustable
  rectangles, aspect ratios, and composition guides, or straighten
  horizons and vertical surfaces by dragging a line or entering an angle.
  Both tools save a new file beside the original, and both are also
  available from the command line and MCP (see below).
- **AI photo descriptions, built in** — ThunderCraft describes
  photos itself with **Auto Describe**: it combines recognised
  faces, the photo path, and any `context.md` / `context.txt`
  beside the photo (a folder notes file describing the trip,
  place, or event; `context.md` wins, capped at 8,000
  characters, and the prompt treats it as verified facts about
  the photo), then asks a
  vision model — locally via [Ollama](https://ollama.com/) (full
  privacy, default) or through any OpenAI-compatible endpoint you
  configure (OpenAI, OpenRouter, vLLM…). Descriptions live in
  same-name `.txt` sidecars next to each photo, the same format
  written by the companion
  [Bulk-Photo-Descriptor](https://github.com/jkoornneef/Bulk-Photo-Descriptor)
  project, so sidecars from that tool work too. ThunderCraft
  shows descriptions in the Preview pane, hover text, and View
  caption, searches their words (`church`, `blurry:8`,
  `has-description`…), shows **Blurry**/**Subjectless** quality
  badges from the description tags, and keeps sidecars attached
  through copy/move/rename/delete.
- **Batch operations** — rotate, flip/mirror, resize, crop, straighten,
  convert, rename (templates with counters, dates, and placeholders),
  copy, move, duplicate, and delete the selection or basket. Transforms
  write new files by default.
- **Automation** — the same jobs are available headlessly from the
  command line and through an MCP server (stdio or loopback HTTP)
  for AI helpers, plus a live window control channel. See below.

## Screenshots

| Manage — grid, preview with AI description, basket | Map — GPS pins on OpenStreetMap tiles |
| --- | --- |
| ![Manage view](docs/images/manage.jpg) | ![Map view](docs/images/map.jpg) |

| Timeline — time progression | Crop — adjustable rectangle and ratio tools |
| --- | --- |
| ![Timeline view](docs/images/timeline.jpg) | ![Crop tool](docs/images/crop.jpg) |

| Face recognition — name faces in the big photo view | People — maintain the known-face database |
| --- | --- |
| ![Named face rectangles](docs/images/facerec1.jpg) | ![Known People database](docs/images/facerec2.jpg) |

| Straighten — horizon and vertical alignment | |
| --- | --- |
| ![Straighten tool](docs/images/straighten.jpg) | |

## Building

The Rust application lives in the [`app/`](app) directory.

### Prerequisites

- Rust and Cargo — see https://www.rust-lang.org/tools/install

### Build and run

On Windows, use the convenience batch files from the repository root:

```bat
build-debug.bat
build-release.bat
```

Both accept any additional arguments for Cargo. They produce:

- Debug: `app/target/debug/thundercraft.exe`
- Release: `app/target/release/thundercraft.exe`

Or build manually from the repository root:

```powershell
Set-Location app
cargo build
cargo run
```

To build an optimized release executable:

```powershell
cargo build --release
```

### Test

```powershell
cargo test
```

## Command line

ThunderCraft can run headlessly without opening the window:

```powershell
thundercraft --cli help
```

The `--cli` flag may be omitted when the first argument is a command;
a copy of the executable named `thundercraft-cli` always runs in CLI
mode. Run `thundercraft --cli help` for the complete, current option
list.

Common commands:

```powershell
thundercraft --cli list "C:\Photos\Camera Roll" --json
thundercraft --cli info IMG_001.jpg
thundercraft --cli rotate a.jpg b.jpg --degrees 90 --out-dir .\fixed
thundercraft --cli flip a.jpg --axis horizontal
thundercraft --cli mirror a.jpg
thundercraft --cli resize *.jpg --width 1200 --out-dir .\small
thundercraft --cli crop *.jpg --left 0.1 --top 0.1 --right 0.9 --bottom 0.9 --out-dir .\cropped
thundercraft --cli crop *.jpg --ratio 16:9 --out-dir .\framed
thundercraft --cli straighten *.jpg --angle -4 --out-dir .\level
thundercraft --cli convert *.jpg --format png --out-dir .\png
thundercraft --cli rename *.jpg --template "Photo_###" --dry-run
thundercraft --cli copy a.jpg b.jpg --to D:\Backup
thundercraft --cli move a.jpg --to D:\Moved
thundercraft --cli duplicate a.jpg
thundercraft --cli delete old.jpg --yes
thundercraft --cli run a.jpg --cmd rotate --params '{"degrees":90}' --out fixed.jpg
thundercraft --cli batch --actions grade.json --in .\raw --out .\graded
thundercraft --cli tools
thundercraft --cli status --json
```

Notes:

- Transforms write new files by default; use `--in-place` to replace
  the originals.
- `--dry-run` reports what rename, copy, move, duplicate, delete, and
  transform commands would do without changing files.
- Delete requires an explicit `--yes`.
- `--json` gives machine-readable output.
- Rename templates support `*` for the original name, `#` runs such as
  `Photo_###` for a padded counter, and placeholders such as `{n}`,
  `{name}`, `{ext}`, `{YYYY}`, `{MM}`, `{DD}`, `{Width}`, and
  `{Height}`. `--prefix TEXT` is also available.
- Batch action files are JSON lists, for example:
  `[{"cmd":"rotate","degrees":90},{"cmd":"resize","width":1200}]`.
  `crop` and `straighten` work in batch and `run` chains too, for
  example `{"cmd":"straighten","angle":-4}` or
  `{"cmd":"crop","params":{"ratio":"16:9"}}`.

Run `thundercraft --cli help` for the full list of commands and
options.

## MCP server

Start the MCP server over stdio—the usual way MCP clients launch
servers:

```powershell
thundercraft --cli mcp
```

Example MCP client configuration (use the full path to your
`thundercraft.exe`):

```json
{
  "mcpServers": {
    "thundercraft": {
      "command": "C:\\path\\to\\thundercraft.exe",
      "args": ["--cli", "mcp"]
    }
  }
}
```

Exposed tools:

- `thundercraft_list_folder`
- `thundercraft_get_info`
- `thundercraft_rotate_images`
- `thundercraft_flip_images`
- `thundercraft_resize_images`
- `thundercraft_crop_images`
- `thundercraft_straighten_images`
- `thundercraft_convert_images`
- `thundercraft_rename_images`
- `thundercraft_copy_images`
- `thundercraft_move_images`
- `thundercraft_duplicate_images`
- `thundercraft_delete_images` (requires `confirm: true`)
- `thundercraft_batch_actions`
- `thundercraft_server_info`

For machine-readable tool definitions, run:

```powershell
thundercraft --cli tools --json
```

### HTTP transport

ThunderCraft can also serve MCP over loopback HTTP:

```powershell
thundercraft --cli mcp --transport http --bind 127.0.0.1:8787
```

This serves `POST /mcp` and `GET /health`. A non-loopback bind
requires `--allow-remote` and the
`THUNDERCRAFT_MCP_BEARER_TOKEN` environment variable.

### Live window control

Launch the window with `--control` (optional `--control-port N`;
default port 8791) to expose the same tools over loopback HTTP at
`GET /health` and `POST /mcp`, including live window status such as
the current folder, selection, and basket.

See the [app README](app/README.md) for feature details,
built-in Auto Describe, photo-description sidecars, face
recognition, and the face demo launch flags (`--faces-demo`,
`--faces-person-demo`).

## Continuing development in Craft Anything

ThunderCraft was built with [Craft Anything](https://github.com/storytold/craft-anything),
and this folder can also serve as a Craft Anything project:
`craft.json` describes the project, `app/` holds the Rust
application, and `capture/`, `checks/`, `inbox/`, `pinned/`, and
`investigation.cany/` hold its study data. Those Craft Anything
data files are local working data excluded from Git by `.gitignore`
— keep them on your machine to resume the same project.

### Open it in the Craft Anything app

1. Install Craft Anything from its
   [releases](https://github.com/storytold/craft-anything/releases)
   and sign in to your coding agent under Settings → AI (Claude Code,
   GitHub Copilot CLI, Codex, and others are supported). Run
   `craft-anything-cli doctor` to see what is missing.
2. Open this folder as the project (add its parent under
   Settings → General → project folders, or use **Choose a folder…**
   under Start). Because the folder already holds a project, Craft
   Anything keeps its saved target, settings, and stack, and your
   prompt becomes a follow-up — no "existing files" question needed.
3. Describe the next change in the project's prompt box. Approve
   commands as needed — Craft Anything asks before running a new
   kind of command such as `cargo`.

### Continue from the CLI

```powershell
craft-anything-cli rebuild - "Describe the next change" --continue-in "<path-to-this-folder>"
```

To resume where the last run stopped instead (the request is
ignored), add `--resume`. Useful checks:

```powershell
craft-anything-cli project-show --project "<path-to-this-folder>" --limit 5
craft-anything-cli project-list
craft-anything-cli ai list
```

If you clone only the Git source (no `craft.json` data), create the
project around the existing code instead:

```powershell
craft-anything-cli rebuild - "Describe the next change" --project-folder "<path-to-this-folder>" --existing edit
```

Clean room mode (the default) does not read the original target's
internals; Deep mode (`--deep`) is required for tools that inspect
local files and executables. Because ThunderCraft's own source is
already here, continuing development normally means editing `app/`
in place rather than rebuilding the application from captures.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Security reports:
[SECURITY.md](SECURITY.md). Changes: [CHANGELOG.md](CHANGELOG.md).

> **Note:** Craft Anything project data (`craft.json`, `capture/`,
> `checks/`, `inbox/`, `investigation.cany/`, `pinned/`, and the
> `feed.json` / `transcript.json` / `usage.json` activity files) is
> local working data and intentionally not committed — see
> `.gitignore`.

## License

MIT — see [LICENSE](LICENSE).
