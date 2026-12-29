# ThunderCraft — Features

A "can it do this?" list. Based on the current code (version 0.3.0, plus
the changes in the working tree).

## Viewing and browsing

- **Manage view (folder grid):** yes. Thumbnails with folder tiles,
  multi-select (Ctrl / Shift click), grouped view, and a Preview pane
  on the left.
- **Big single-photo View:** yes. Enter or double-click opens it.
  Enter / Esc goes back to the folder.
- **PDF viewing:** yes. PDFs appear in folders; thumbnails and
  previews show page 1. In the big View, Page Up / Page Down or the
  page buttons navigate pages. Zoom works as for photos (Num + / Num -,
  full size, fit width/height, Zoom To, click-and-hold, drag to pan) and
  re-renders the page sharper.
  PDFs are not photo-editing targets; PDF forms and links are not
  interactive.
- **Move between photos:** yes. Arrow keys or the mouse wheel (one
  wheel notch = one photo).
- **Zoom:** yes. Num + / Num - step through set percentages
  (1% to 2000%), `/` is full size, Num `*` fits the window,
  Alt+Right fits width, Alt+Down fits height, `Z` opens Zoom To.
- **Click and hold to zoom 100%:** yes. Hold the mouse on the photo
  for about 150 ms. It jumps to 100% at that spot while you hold.
  Not active while drawing a face box.
- **Zoom Lock (same % on the next photo):** yes (`Ctrl+Num /`).
- **Pan Lock (same pan spot on the next photo):** yes (`L`).
- **Full screen:** yes (`F`).
- **Slideshow:** yes. On/off switch at the top. 1 to 120 seconds per
  slide (default 3).
- **Folder tree:** yes. Drives, Libraries shortcuts, expand/collapse,
  right-click to paste or exclude from cache.
- **Path bar:** yes. Click a breadcrumb to open, click `›` for its
  subfolders, or click the empty space to type or paste a path.
- **Sort:** yes. Filename, Size, Image Type, Date Taken, Modified
  Date, Image Dimensions, Location. Forward or backward.
- **Group:** yes. Image Type, Date Taken, File Size.
- **Thumbnail size:** yes. Slider, plus List / Grid / Small / Medium /
  Large choices.
- **Properties dialog:** yes. File, image, EXIF and IPTC details.
- **Open Containing Folder / Copy As Path:** yes.
- **Show on Map:** yes (from the photo menu).
- **Undo for file changes (rotate, delete, etc.):** no. Face actions
  have Undo, but file changes do not.
- **Video or audio files:** no. Pictures only.

## File formats

- **View and thumbnail:** JPG/JPEG (also .jpe, .jfif), PNG, BMP, GIF,
  TGA, TIFF, WEBP, plus PCX and WBMP (built-in codecs).
- **Wrong extension:** mostly handled. The decoder is chosen by the
  file's first bytes, so a PNG named `.jpg` still opens.
- **Listed but not decoded:** `.jp2` and `.psd`. They show in the
  folder list, but the app cannot open them.
- **Convert output formats:** JPG, PNG, BMP, GIF, TIFF, WEBP, TGA,
  PCX, WBMP.
- **Convert options:** JPEG quality (progressive, optimise, sampling,
  thumbnail, DCF), PNG interlaced, output folder or subfolder,
  overwrite choice (Ask / Replace / Skip / Rename), keep or remove
  originals, keep modified date and metadata.
- **RAW camera files (CR2, NEF, ARW, DNG):** no.
- **HEIC / HEIF / AVIF:** no.
- **Animated GIF / WebP / PNG (8-bit APNG) playback:** yes, in the
  big View only. Thumbnails and previews stay still; an APNG's
  separate poster image stays the thumbnail. Animation timing and
  loop counts are respected. Playback pauses while drawing a face
  box, cropping or straightening. Multi-page TIFF is shown as a
  still image.

## File operations

- **Copy, Cut, Paste:** yes. Ctrl+C / Ctrl+X / Ctrl+V, with Explorer's
  same-folder rule (paste in the same folder makes a copy).
- **Copy to Folder / Move to Folder:** yes (Alt+C / Alt+M).
- **Duplicate:** yes. Makes a `name_copy.ext` file.
- **Delete:** yes. Asks first, then sends the item to the Windows
  Recycle Bin. Shift+Delete skips the Recycle Bin and deletes the
  item permanently (also after the confirm box). Sidecars go with
  the photo.
- **Rename (one item):** yes (F2). Also renames a folder.
- **Batch Rename:** yes. Template (`*`, `#` counters, letters or
  numbers, start number), Search and Replace, case change (file name,
  extension or both), preview of new names, automatic conflict names
  (`_1`, `_2`). Sidecars follow through the swap correctly.
- **New Folder:** yes (right-click blank space).
- **Sidecars follow copy / move / rename / duplicate / delete /
  resize / convert:** yes. A `.txt` sidecar moves, copies or deletes
  with its photo.
- **Name clash prompt:** yes. Ask, Replace, Skip, Rename, or apply
  the same answer to all.
- **Recycle Bin:** yes. Normal delete in the window and in CLI/MCP
  moves files and folders to the Windows Recycle Bin (after the
  confirm box). Shift+Delete in the window skips the Recycle Bin
  and deletes permanently. If Windows cannot recycle a path, the app
  deletes it permanently. Duplicate and sync removals go to
  quarantine instead.

## Drag and drop

- **Drag photos out to Explorer or another app:** yes. A real Windows
  file drag starts when the drag leaves the window. Copy / Move
  follows the keys and the drop target. Move refreshes the folder.
- **Drag to a folder inside the app:** yes. Drop on a folder tile,
  tree row, breadcrumb, or the open folder's blank space.
- **Right-button drag to a folder:** yes. Shows Copy here / Move here
  / Cancel.
- **Modifier keys:** yes. Ctrl = copy, Shift = move, plain = Explorer's
  same-drive rule.
- **Drag from the basket:** yes. Carries the picked basket photos.
- **Drag files IN from Explorer or another app:** yes.
  - Drop on the **Basket** strip: adds image files to the basket (like
    Add to Image Basket). Folders and non-images are skipped.
  - Drop in **Manage** view: copies or moves the files into the folder
    under the pointer (folder tile, tree row, breadcrumb) or the open
    folder. Ctrl = copy, Shift = move, plain = same-drive rule.
  - A photo's `.txt` description sidecar comes with it. If the drop
    also includes that sidecar, it is copied or moved only once.
  - The target is outlined in blue while you drag over it.
  - In Map, Timeline and People views only the basket strip takes a
    drop.
- **Drag folders out to Explorer:** yes, the same outbound drag works
  for folder tiles.
- **Paste files from Explorer (Ctrl+C / Ctrl+V):** yes. The clipboard
  uses Windows file lists.

## Image Basket

- **Add / remove selection:** yes (Ctrl+B / Alt+X). Show or hide it
  from the Panes menu.
- **Select several basket photos:** yes. Click, marquee drag, Ctrl+A,
  Select None, or right-click menus.
- **Basket bulk actions:** Move, Copy, Rename / Convert, Convert,
  Smart Shrink, Clear. Also right-click a basket photo.
- **Basket on the Map / Timeline:** yes. Map shows basket photos as
  orange pins. Timeline can show the basket order.
- **Resize the basket pane:** yes. Drag the handle at its top edge.
- **Re-order basket photos by dragging:** no.

## Search, filter and select

- **Search box:** yes. Matches file names and descriptions. Every
  word must match.
- **Structured search words:** `ext:jpg,png`, `taken:2020`,
  `taken:>=2020-01-01`, `taken:2020-01-01..2020-12-31`,
  `modified:2024-03`, `before:` / `after:`, `min-width:1920`,
  `max-height:1000`, `min-size:1MB`, `max-size:10MB`,
  `size:1MB..3MB`, `city:`, `province:`, `country:`, `place:`,
  `has-gps`, `no-gps`, `near:lat,lon` + `radius:10km`,
  `person:Jane_Doe`, `orientation:portrait|landscape|square`.
- **Quality search words:** `blurry`, `blurry:8`, `subjectless`,
  `subjectless:8`, `has-description`, `no-description`, `deep-skin`,
  `skin-tone:deep|brown|medium|fair`.
- **Filter menu:** yes. File type, quality words, has GPS, no
  description, portrait, landscape, wide 1920px+, brown/deep skin
  tone faces.
- **Select menu:** yes. Select All, Select None, Invert Selection,
  Add to Basket, Show Basket on Map.
- **Saved searches:** no.

## Photo tools (transforms)

- **Rotate Right / Rotate Left:** yes (Ctrl+J rotates right). Changes
  the file in place. Uses the displayed orientation.
- **Flip Horizontal / Vertical (mirror):** yes. In place.
- **Resize:** yes. Percentage (width, height or both), pixel size
  (keep aspect ratio, fit within), or print size (inches / cm / mm +
  DPI). Options: replace originals, renamed copies in the source
  folder, or copies in a chosen folder; overwrite Ask / Replace /
  Skip / Rename; keep modified date; keep metadata; output format;
  JPEG and PNG options.
- **Crop:** yes, in the big view. Free-form or fixed ratios (16x9,
  2x3, 3x4, 4x5, 5x7, square, original, last used), rotate the crop
  rectangle 90°, guide helpers (Rule of Thirds, Golden Spiral, Golden
  Ratio, Diagonal, Triangle, Grid 10x10). Saves a new `*-crop.*` file
  beside the original.
- **Straighten:** yes, in the big view. Drag a line or type an angle.
  Modes: Horizontal, Vertical, Auto. Crop away empty corners or fill
  them white. Saves a new `*-straighten.*` file.
- **Convert file format:** yes (Ctrl+Alt+F), plus "Last Used
  Settings".
- **Smart Shrink to target size:** yes. For oversized JPEGs:
  re-encode at quality 85 first; if still over, shrink dimensions in
  90% steps (80% first when far over) with no extra quality loss;
  stop at target + tolerance; flag for review instead of ruining the
  photo. Options: target MB (default 1.3), tolerance (2%), max
  passes (4), keep original as `-original`, dry run table.
  Non-JPEGs are skipped.
- **Prevent file changes with dry run:** yes, in the CLI and Smart
  Shrink dialog. Crop, straighten and resize always keep a new copy
  or use their own options.

## Descriptions and AI (Auto Describe)

- **Description sidecars:** yes. A same-name `.txt` file beside the
  photo (for example `IMG_0001.jpg` and `IMG_0001.txt`). Same format
  as Bulk-Photo-Descriptor, so sidecars from that tool work.
- **Only `.txt` counts:** yes. `.md` files beside a photo are
  ignored.
- **Where descriptions show:** Preview pane, hover text, Properties,
  and the big view (when the Description switch is on).
- **Quality badges:** yes. `**Blurry Photo**-9` and
  `**Subjectless Photo**-7` tags on the first line make badges. You
  can hide the badges in Settings (the code and search still work).
- **Auto Describe — this photo or whole folder:** yes. Skips photos
  that already have a `.txt` in folder runs. Cancel stops after the
  current photo.
- **Prompt content:** recognised face names with boxes, the photo
  path, and an optional folder `context.md` / `context.txt` (up to
  8,000 characters) as verified facts.
- **AI service:** local Ollama (default, nothing leaves the PC) or
  any OpenAI-compatible endpoint (address, model, API key, or the
  `OPENAI_API_KEY` version variable). Timeout per photo is set.
- **Embedded descriptions:** yes. Read from the photo's IPTC
  Description, else EXIF Image Description, else EXIF User Comment.
  When both a sidecar and an embedded description exist, the sidecar
  is the one shown.
- **Edit Description popup:** yes. Right-click a photo (Description >
  Edit Description...), Tools > Description, or Properties > Edit
  Description. It edits the sidecar when the shown text comes from a
  sidecar, edits the image file's metadata when it comes from the
  image, and creates a sidecar when there is no description yet.
  Leading quality tags stay as they are.
- **Extract Description to Sidecar:** yes, for one or many selected
  photos. Copies the embedded description into the photo's `.txt`
  sidecar. Skips photos with no embedded description or with an
  existing sidecar.
- **Push Sidecar Description into Image:** yes, for one or many
  selected photos. Writes the sidecar text into the image's embedded
  metadata. JPEG only; the sidecar file stays. Skips photos with no
  sidecar.
- **`.xmp` description sidecars:** not read for descriptions. XMP is
  used only for face names (see Faces).

## Faces and People

- **Face detection:** yes. Built-in finders (YuNet neural network,
  Haar cascade, skin-tone fallback). No downloads needed.
- **Face recognition / people:** yes. Face fingerprints are stored
  locally in `faces.db` (in your user profile). Photos are scanned
  once. Everything stays on this computer.
- **Teach people:** yes. Name a face box, pick from Recent or
  matching names, or add a missed face by drawing a box.
- **Suggestions:** yes. Never auto-confirmed. Review queue with
  Correct, Stranger, Someone else, Not a face, Apply to all, Undo.
- **Discover unknowns:** yes. Groups recurring unnamed faces so you
  can name them.
- **Children growing up / eras:** yes. Birth dates, dated eras,
  date-aware matching, eras timeline, merge, hidden people.
- **Import people from folders:** yes.
- **Write names to XMP sidecars:** optional, off by default. Reads
  existing XMP back in.
- **Skin tone search:** yes, measured tone only (`deep-skin`,
  `skin-tone:`). Not a race or nationality label.
- **Faces on the big photo:** yes, a Faces switch shows boxes.
- **Missed or wrong face:** yes. Draw a box, ignore, mark "not a
  face", or move to another person.
- **Remove a face or a person:** yes. Photos are never touched.

## Map

- **Map view:** yes. Real OpenStreetMap tiles at each photo's GPS.
- **Pins:** selected = blue, basket = orange, rest of folder = grey.
- **Photos without GPS:** no pin shown.
- **Pan / zoom / open photo:** yes. Drag to pan, scroll to zoom,
  click a pin and press Enter.
- **Scope:** selection, basket, or whole folder.
- **Offline use:** tiles are cached after the first look. The first
  look needs internet.
- **Place names:** read from the photo's own metadata (no online
  lookup).

## Timeline

- **Timeline view:** yes. Photos in taken-date order (oldest first).
- **Scope:** selected and basket photos; whole folder when nothing is
  selected. A single selection narrows to that photo.
- **Controls:** drag the slider, click a thumbnail (select), double
  click (view), or Play.

## Sync Photos (backup)

- **Sync two folders:** yes (Tools → Sync Photos). Compares two
  folders recursively by relative path.
- **What it shows:** identical, differing, left-only and right-only
  photos.
- **Review mode (default):** read-only. Never changes files.
- **Mirror mode:** prepares copies left-to-right and quarantined
  removals on the right so the right side matches the left. Still
  needs explicit confirmation to apply.
- **Different or conflicting versions:** never auto-selected.
- **Pick actions:** checkboxes, select all visible differences, or a
  folder and its children. Left/right arrows stage a direction; `=`
  keeps them different.
- **Preview before apply:** yes. Shows the concrete copy, replace and
  delete paths.
- **Descriptions in sync:** yes. Description sidecars are compared
  too. In Mirror, when the photos are equal but a sidecar is only on
  one side, the extra sidecar is quarantined so the two sides match.
- **Removals:** quarantined for recovery, not permanently deleted.
- **Protected folders / backups:** excluded from removal candidates
  unless you explicitly opt in.
- **Scheduling or automatic sync:** no. It runs when you start it.

## Find Duplicates

- **Find duplicate photos:** yes (Tools → Find Duplicates). Groups
  full-file SHA-256 matches (exact bytes only).
- **Similar photos (not exact):** no. No similarity or visual match.
- **Default selection:** none. Nothing is selected for removal.
- **Choose a keeper:** yes. Each group keeps at least one copy.
- **Table:** photo, folder, group, created, modified, date taken,
  type, and **Description file** column (shows the sidecar, whether
  it removes with the file, or is kept because another copy uses
  it). Row tooltip shows the sidecar path and outcome.
- **Description sidecars:** yes. A removed duplicate takes its sidecar
  to quarantine, unless another copy in the group shares that sidecar
  (then it is kept).
- **Remove duplicates:** yes, after confirmation. Removed files go to
  quarantine with a journal, not permanent delete.
- **Backup / protected folders:** not removal candidates unless
  opted in.

## Quarantine and safety

- **Restore quarantined files:** yes (Tools → Cache Maintenance).
  Pick an item, set a destination, Restore.
- **Purge quarantine:** yes. Needs the "Confirm quarantine purge"
  tick.
- **Recovery journal:** yes. Removals are staged and journaled.
- **Delete confirmation:** yes, for normal delete, duplicate removal
  and mirror apply.

## Cache and library

- **Photo cache database:** yes. One SQLite file (`photo_cache.db`)
  with details, dates, GPS place, description, quality scores,
  fingerprints, and shared thumbnails.
- **Thumbnail cache:** yes. One thumbnail per file fingerprint,
  shared by identical copies.
- **Works without the cache:** yes. The app still views photos if the
  database cannot open.
- **Cache Maintenance:** yes. See size, compact the database, open
  the DB folder, list / restore / purge quarantine, exclude folders.
- **Exclude a folder from cache:** yes. Right-click the folder,
  Include in Cache to undo.
- **Search without a folder:** yes, in the CLI (`search` uses the
  indexed database by default).
- **Library backup roles:** yes, as data. Backup links and protected
  folders are set explicitly; the CLI and MCP include them.

## Settings

- **Blurry / Subjectless badges:** show or hide.
- **Description in the big view:** show or hide (off by default).
- **Slideshow seconds:** 1 to 120, quick choices 2 / 3 / 5 / 10 / 30
  / 60.
- **Open image types with ThunderCraft:** per-type file associations
  (Windows only): .jpg, .jpeg, .jpe, .jfif, .png, .bmp, .gif, .webp,
  .tif, .tiff. Also File → Set as Default Image Viewer.
- **Auto Describe service:** Ollama or OpenAI-compatible, address,
  model, API key, timeout.
- **Settings are remembered:** yes, saved in a settings file.
- **Dark / light theme:** no. Dark theme only.

## Automation

- **Command line (headless):** yes. `thundercraft --cli <command>`
  (or drop `--cli`). Commands include `list`, `search`, `info`,
  `rotate`, `flip`, `resize`, `smart-resize`, `crop`, `straighten`,
  `convert`, `rename`, `copy`, `move`, `duplicate`, `delete`, `run`,
  `batch`, `sync-photos`, `find-duplicates`, `apply-photo-plan`,
  `tools`, `status`, `mcp`, `version`, `help`.
- **CLI safety:** `--dry-run` on file changes, delete needs `--yes`,
  transforms write new files by default, `--json` for machine output.
- **MCP server:** yes. Stdio (`thundercraft --cli mcp`) or loopback
  HTTP (`--transport http --bind 127.0.0.1:8787`). Non-loopback needs
  `--allow-remote` and `THUNDERCRAFT_MCP_BEARER_TOKEN`.
- **MCP tools:** list folder, search images, get info, rotate, flip,
  resize, smart resize, crop, straighten, convert, rename, copy,
  move, duplicate, delete (needs confirm), sync photos, find
  duplicates, apply photo plan, batch actions, server info.
- **Live window control:** yes. Run the window with `--control` to
  query the open folder, selection and basket over loopback HTTP.
- **Same search in window, CLI and MCP:** yes.

## Missing or limited (quick list)
### These are not necessarily planned for support
- No video or audio.
- No RAW, HEIC/AVIF, or `.jp2`/`.psd` decoding.
- No general Undo for file changes.
- No similar-photo duplicate search (exact bytes only).
- No scheduled or automatic sync.
- No saved searches.
- No light theme.
- Smart Shrink works on JPEG/JPG only. It skips other formats.

