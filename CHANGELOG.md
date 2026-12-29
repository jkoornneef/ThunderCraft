# Changelog

All notable changes to ThunderCraft will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.3.0] - 2026-12-29

### Added

- Pure-Rust PDF viewing with first-page thumbnails and previews,
  background multipage rendering, Page Up/Page Down navigation,
  on-screen page controls, zoom re-rendering, and password prompts.
- Animated GIF, animated WebP, and 8-bit APNG playback in the big
  View, while thumbnails and previews remain still.
- Windows file drag-and-drop: drag photos to Explorer or another app,
  drag into folders and the basket, and keep description sidecars
  together with their photos.
- Embedded image-description editing for JPEG, plus extracting an
  embedded description to a sidecar and pushing a sidecar description
  back into a JPEG.
- Windows Recycle Bin support for normal deletes and Shift+Delete for
  permanent deletion, in the window and automation workflows.
- Persistent image-order, thumbnail, cache, pane, and viewer
  association improvements.
- Photo sync planning and exact duplicate discovery foundations:
  read-only review plans, explicit mirror planning, backup/protected
  folder classification, stale-hash revalidation, journaling and
  quarantine recovery. Added `sync-photos`, `find-duplicates`,
  `apply-photo-plan`, `thundercraft_sync_photos`,
  `thundercraft_find_duplicates`, and
  `thundercraft_apply_photo_plan`.

- Crop and straighten are now available headlessly, with the same
  behaviour as the big-view tools: CLI commands
  (`thundercraft --cli crop …`, `thundercraft --cli straighten …`),
  MCP tools (`thundercraft_crop_images`,
  `thundercraft_straighten_images`, also served by the `--control`
  window channel), and `run`/`batch` actions. Crop accepts a pixel
  box, a `[x,y,width,height]` rect, fractional edges, or a centred
  ratio box; straighten accepts an angle or a horizon/vertical
  line with a mode. Both write new files by default and support
  `--in-place` and `--dry-run`.

### Changed

- Reworked People and face-recognition workflows, unknown-face
  suggestion controls, and face-indexing performance.
- Expanded CLI/MCP automation for folder listing, search, crop,
  straighten, and photo-plan operations.
- Fixed window-menu, click, mouse-wheel, timeline, cache-dialog, and
  pane-resizing regressions.

### Documentation

- README now opens with a note for release users: ThunderCraft is
  unsigned, so Windows Security (Microsoft Defender) SmartScreen
  and Controlled Folder Access may need the app allowed through
  before it can save edits into protected personal folders
  (Documents, Pictures, Desktop, Downloads, …).
- Added the complete feature matrix and main README coverage for
  animation and PDF viewing.

## [0.2.0] - 2026-12-17

### Added

- Built-in Auto Describe: Tools → Auto Describe describes the open
  folder or a single photo, combining recognised faces, the photo
  path, and optional folder context. Models run locally via Ollama
  (default) or through any configured OpenAI-compatible endpoint.
  Descriptions are written to the same `<stem>.txt` sidecars used
  by Bulk-Photo-Descriptor, so sidecars from that tool remain
  fully compatible.
- Expanded face-recognition People workflows from the latest
  development tree.
- Improved face finding: skin-density ratios that work across
  skin tones, mask opening plus eye/mouth rescue for faces
  merged into backgrounds, and a second, colour-blind
  Viola–Jones Haar-cascade finder embedded in the program
  (embedded `haarcascade_frontalface_default.xml`). Overlapping
  detections merge; `--faces-check` reports each finder's count.
- Face skin-tone search (`deep-skin`, `skin-tone:deep/brown/
  medium/fair`) over measured, brightness-normalised face tones.
- Image cropping in the big view, with adjustable bounds, aspect
  ratios, composition guides, and a copy-based `*-crop.*` result.
- Image straightening in the big view, with horizontal, vertical,
  and automatic modes, optional corner cropping, and a copy-based
  `*-straighten.*` result.
- README screenshots for the Manage, Map, Timeline, Crop, and
  Straighten views.

## [0.1.0] - 2026-12-07

First public release.

### Added

- Photo viewer inspired by ACDSee 2020: folder browsing, single-photo
  view, sorting, selection basket, and batch operations (rotate,
  flip/mirror, resize, convert, rename, copy, move, duplicate, delete).
- Photo-description sidecars: same-name `.txt` files are shown as the
  photo's description, with blurry/subjectless quality badges and
  search support.
- Face recognition (People tab): faces are fingerprinted and stored
  locally in `faces.db`; teaching people and rebuilds are supported.
  Everything stays on your computer.
- Headless CLI (`thundercraft --cli ...`, or any command as the first
  argument) with transforms, file operations, JSON batch action
  files, `--dry-run`, `--json`, and rename templates.
- MCP server over stdio with 13 tools, plus optional loopback HTTP
  transport (`POST /mcp`, `GET /health`; remote binds require
  `--allow-remote` and `THUNDERCRAFT_MCP_BEARER_TOKEN`).
- Live window control channel (`--control`) exposing the running
  window's folder, selection, and basket over loopback HTTP.
- Windows `build-debug.bat` / `build-release.bat` convenience scripts.
