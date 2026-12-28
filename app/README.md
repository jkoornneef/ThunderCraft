# ThunderCraft — photo descriptions, command line and MCP

## Map and Timeline (already developed)

The **Map** and **Timeline** tabs at the top are finished views,
not placeholders:

- **Map** plots the selected photos (blue pins), basket photos
  (orange pins) and the rest of the folder (grey) on real
  OpenStreetMap tiles at each photo's exact GPS coordinates
  (photos without GPS are not shown on the map). The first view
  needs an internet connection; tiles are then cached. Drag to
  pan, scroll to zoom, and click a pin then press Enter to view
  that photo.
- **Timeline** is the time progression line: your selected and
  basket photos in chronological order (oldest first) — even a
  single selected photo narrows it to that photo. With nothing
  selected and an empty basket it shows the whole folder instead,
  and the heading says which it is. Drag the slider or press
  Play to move through them.
- Right-clicking a photo, a folder, or a basket picture in
  **Manage** offers **Copy As Path** (as in the big view): the
  full quoted path(s) go to the clipboard as plain text, ready
  to paste anywhere.
- In **Manage**, opening a different folder always starts at the
  top of that folder's list; reloading the same folder (after a
  rename, delete or edit) keeps your scroll place.

## Searching and filtering — one filter everywhere

The window's **Search** box, the **Filter** menu, the command
line (`search`, and `list` with filters), the MCP
`thundercraft_search_images` tool (and the `--control` window
channel, which serves the same tools), and `batch` all take the
**same filter**. What you can ask in one place you can ask in
every place, with the same answers.

**Words.** Plain words match file names and descriptions (every
word must match). The existing quality words still work:
`blurry`, `blurry:8`, `subjectless`, `subjectless:8`,
`has-description`, and the skin-tone word `deep-skin`
(brown-or-deep measured face tone; see Faces). Structured words
narrow by everything else:

| Word | Meaning |
| --- | --- |
| `ext:jpg,png` | file extension(s) |
| `taken:2020` / `taken:2020-06` / `taken:2020-06-15` | taken in that year / month / day |
| `taken:>=2020-01-01`, `taken:<2021` | operators `>= > <= < =` |
| `taken:2020-01-01..2020-12-31` | explicit range (`..` spans; either side may be empty) |
| `modified:2024-03` | modified (edited) in that period, same forms |
| `before:2020-01-01` / `after:2020-01-01` | taken-date bounds |
| `min-width:1920`, `width:>=1920`, `max-height:1000` | pixel dimensions |
| `min-size:1MB`, `max-size:10MB`, `size:1MB..3MB` | file size (`KB` = 1024) |
| `city:Toronto`, `province:Ontario`, `country:Canada`, `place:Toronto` | place names from the photo's own metadata |
| `has-gps` / `no-gps` | GPS present / absent |
| `near:43.65,-79.38` + `radius:10km` | within a radius of a point (`within:10km@43.65,-79.38` in one word) |
| `person:Jane_Doe` | confirmed face name (`_` stands for a space) |
| `orientation:portrait` / `landscape` / `square` | photo shape |

Dates also accept `YYYY-MM-DDTHH:MM:SS` and Unix timestamps.
Sort keys are `name`, `size`, `type`, `date` (modified),
`taken`, `width`, `height`, `dimensions` and `location`
(country → province → city → GPS), plus `--desc`. Results page
with `limit`/`offset`; `total` always counts every match.

**Structured parameters** mean the same thing without word
syntax, and win over the words for the same condition:
`query`, `extensions`, `taken_from`/`taken_to`,
`modified_from`/`modified_to`, `min_size`/`max_size`,
`min_width`/`max_width`, `min_height`/`max_height`, `city`,
`province`, `country`, `place`, `lat`+`lon`+`radius_km`,
`min_lat`/`max_lat`/`min_lon`/`max_lon`, `has_gps`, `people`,
`blurry_min`, `subjectless_min`, `has_description`,
`orientation`, `sort`, `descending`, `limit`, `offset` — on
`search`, on `list`, on `batch` (only matching images are
processed), and in the MCP schemas. Bad values (half a radius
centre, an unparseable date) are refused with a message rather
than silently ignored.

### Command line: `search` (no MCP needed)

```text
thundercraft --cli search --query church --taken-from 2024 --json
thundercraft --cli search --source folder --folder "C:\Photos" --min-width 1920 --has-gps --json
thundercraft --cli search --lat 43.65 --lon -79.38 --radius-km 10 --limit 50 --json
thundercraft --cli list "C:\Photos" --query "blurry:8" --sort taken --json
```

Two sources:

- **Database (default)** — asks ThunderCraft's own indexed
  photo database (`photo_cache.db` at its configured location,
  or `--db <path>` / `THUNDERCRAFT_CACHE_DB`) with SQL. No
  folder is needed: the whole indexed library is searched.
  `--folder DIR` scopes the answer to that branch (`--recursive`
  includes subfolders). Answers come from the stored rows —
  sizes, dimensions, taken/modified dates, GPS, place names,
  descriptions, quality scores, confirmed people — without
  re-reading the photo files.
- **Folder** (`--source folder --folder DIR`) — walks one
  folder on disk and filters what is really there, for photos
  that have never been indexed.

This is the mode **CoraCortex** (or any other tool) drives
through the CLI: call `thundercraft --cli search … --json`
whenever it needs photos — MCP does not need to be running —
and query ThunderCraft's database live instead of ingesting a
copy of the metadata into its own database and keeping it in
sync. Feed the returned `path`s straight back into the other
commands/tools (`rotate`, `copy`, `batch`, …) as needed. A
folder given as a bare positional scopes a database search to
that branch; other bare words become the query:
`thundercraft --cli search church taken:2020`.

Through MCP the same operation is `thundercraft_search_images`
(read-only). Through the window, type the same words in Search
(or pick from the Filter menu: Has GPS, No description,
Portrait/Landscape, Wide 1920px+, plus the quality and
skin-tone entries) — and **Sort → Location** orders by place.

## Crop (in the big view)

![Crop tool: a crop rectangle over the photo with display and ratio controls](../docs/images/crop.jpg)

**Tools → Crop…**, or right-click a photo → **Crop…**, opens the
crop tool on the photo in the big view: the part that will be
removed is dimmed, and the rectangle can be dragged by its body
or resized by its edges and corners. Pressing and dragging in
the dimmed area outside the rectangle starts a brand-new box
anchored at the press point (a plain click outside leaves the
box alone); the new box then moves and resizes like any other.
The rectangle is always
square to the photo — there is no rotate handle. The floating
toolbar under the rectangle has **Accept** (saves the cropped
photo as a new `*-crop.*` file beside the original — the
original is unchanged, and cropping an already-cropped
`*-crop.*` photo simply overwrites it — then shows the new
photo in the big view), **Clear** (exits crop without touching
the photo; Esc does the same), **Rotate Crop Rectangle** (turns
the rectangle 90°, so 8x10 becomes 10x8), a **Display Helper**
dropdown (Rule of Thirds, Golden Spiral — the golden-rectangle
arcs, starting at the bottom-left corner and stretching to fill
the box at any shape, Golden Ratio — guide lines at the phi
divisions, about 0.382 and 0.618 along each axis — Diagonal —
four true 45° lines, one in from each corner, Triangle — the
bottom-left to top-right diagonal with a perpendicular in from
each of the other two corners, Grid 10x10) and a **Ratio** dropdown
(Free Form, Last Applied — the last ratio chosen this session,
Original Proportions, 16x9, 2x3, 3x4, 4x5, 5x7, Square).
Pressing Enter accepts, like Accept — and so does double-clicking
inside the crop rectangle.

**Crop from the command line or MCP:** the same crop is available
headlessly as `thundercraft --cli crop …` / the
`thundercraft_crop_images` MCP tool. Give it one rectangle:
`--x/--y/--width/--height` in pixels, `--rect x,y,width,height`,
fractional `--left/--top/--right/--bottom` edges (0..1, the big
view's own fractions — omitted edges default to the photo edge),
or `--ratio 16:9` (also `3:2`, `square`, `original`, …) for the
largest centred box of that shape, optionally driven by `--width`
or `--height`. Pixel boxes are clamped inside the photo. Like the
other transforms it writes a new `*_cropped.*` file by default
(add `--in-place` to replace the original, `--dry-run` to preview),
and it works inside `run` chains and batch action files
(`{"cmd":"crop","params":{"ratio":"16:9"}}`).

## Smart Shrink to size (re-encode first, shrink only if needed)

**Tools ▸ Smart Shrink to Target Size…** (also in the photo menus,
the big view's menu, the bottom toolbar and the basket menu as
**Smart Shrink Basket Pictures…**) brings oversized camera JPEGs
under a size limit with the least damage:

1. **Phase 1 — re-encode.** Each photo is re-saved at JPEG quality
   85 and measured. If it fits the target, that is the result —
   full resolution kept. If the re-save would be *larger* than the
   original (already heavily compressed), the photo is left alone
   and flagged for review.
2. **Phase 2 — smart resize.** Still over? Dimensions step down
   instead of quality dropping into the mud: **90%** steps, except
   the first step is **80%** when the Phase-1 result is far over
   the target (over ~1.6× it — 2.1 MB at the 1.3 MB default).
   Every step re-encodes at quality 85 from the original pixels
   (no generational loss) and stops as soon as the file fits.
3. **Safety brake.** Still over after the maximum passes
   (default 4) flags the photo for review and writes nothing —
   a 24 MP photo is never silently turned into a thumbnail.

Photos already within the target are left completely untouched,
and non-JPEGs are skipped. Preserved EXIF/IPTC metadata travels
with the result (and is counted in the measured size).

The dialog works on the **selected images**, the **basket**, the
photo in the **big view**, or **every photo in this folder**
(tick **Recurse into subfolders** for subfolders), with:

- **Output target file size** (MB; default 1.3 MB = 1024×1024 bytes)
  and a **Tolerance** slider (default 2% over the target still
  counts as fitting),
- **Max reduction passes** slider (the safety brake),
- **Keep original** — the original is renamed to
  `stem-original.ext` beside the new file instead of being
  replaced outright,
- **Dry run** — shows the summary table and writes nothing:
  Filename | Original Size | New Size | Original Dim. | New Dim. |
  Action Taken (e.g. “Re-encoded (quality 85)”, “Resized 2× (90%
  steps)”, “…needs review”). The same table stays after a real run.

**Headless (CLI / MCP / run chains):**

```text
thundercraft --cli smart-resize C:\Photos --target-size 1.3MB --tolerance 2 --max-passes 4 --recursive --dry-run
thundercraft --cli smart-resize a.jpg b.jpg --target-mb 1.2 --keep-original
```

`thundercraft_smart_resize_images` takes `target_mb` (default 1.3),
`target_bytes` or `target_size`, `tolerance_percent` (2), `quality`
(85), `max_passes` (4), `keep_original`, `recursive`, `out_dir`/`out`
and `dry_run`. Unlike the other transforms it replaces the
originals by default (that is the point of the process); pass
`"in_place": false` to write `*_smart` copies instead. Each item
reports `original_size_bytes`, `new_size_bytes`, the four
dimensions, `action`/`action_code` and `needs_review`, and the
result totals `written`, `already_fits` and `needs_review`.

## Straighten (in the big view)

![Straighten tool: a level line and floating controls over a photo](../docs/images/straighten.jpg)

**Tools → Straighten…**, or right-click a photo → **Straighten…**,
opens the straighten tool on the photo in the big view: a line
with a square handle at each end. Drag the line onto the horizon
(or drag either handle), or drag the line by its middle to move
it whole. The floating bar under the photo has **Apply** (saves
the straightened photo as a new `*-straighten.*` file beside the
original — the original is unchanged, and straightening an
already-straightened `*-straighten.*` photo simply overwrites
it — then shows the new photo in the big view), **Cancel**
(exits without touching the photo; Esc does the same), a **Mode**
dropdown (**Horizontal** levels the line, **Vertical** makes it
upright for a wall or vertical surface, **Auto** levels anything
within 45° of horizontal and uprights anything steeper), a
**Crop image** tick-box, and an **Angle** number. Pressing Enter
applies, like Apply — and so does double-clicking the line
itself (within a few pixels of it).

**Crop image** ticked trims the empty corners the turn leaves
behind: the result is the largest rectangle with the turned
photo's proportions that has no blank edges (a 300×200 photo
turned 35° becomes 178×118, and turned 45° becomes the tall
112×168 — at 45° and beyond the proportions transpose, and at
90° the photo is simply on its side). Unticked fills the new corners with
white and keeps the whole turned photo (300×200 at 45° becomes
354×354). **Angle** shows the rotation that will be applied,
clockwise positive: when the photo was taken at a known tilt,
type the angle there (sign flipped) instead of dragging the
line — the line re-aims to match.

**Straighten from the command line or MCP:** the same straighten is
available headlessly as `thundercraft --cli straighten …` / the
`thundercraft_straighten_images` MCP tool. Pass `--angle DEG` (the
turn to apply, clockwise positive, exactly the big view's Angle),
or describe the line instead: `--line-angle DEG` with
`--mode horizontal|vertical|auto`, the line ends
`--p1 x,y --p2 x,y` (fractions 0..1), or `--line x1,y1,x2,y2`.
Empty corners are cropped away by default, like the ticked
**Crop image** box; add `--no-crop` to keep the whole turned photo
with white corners. It writes a new `*_straightened.*` file by
default (the angle gives the same output size as the big view),
supports `--in-place`/`--dry-run`, and works in `run` chains and
batch files (`{"cmd":"straighten","angle":-4}`).

## Photo sync and exact duplicates

**Tools -> Sync Photos...** compares two folders recursively and lists
identical, differing, left-only and right-only photos. The default
**Review** mode never changes files. **Mirror** mode prepares a preview
of left-to-right copies and right-only quarantined removals so the right
folder would match the left folder. It still requires explicit apply
confirmation. Different and conflicting versions are never auto-selected.

The reconciliation table hides unchanged paths by default. Select
individual checkboxes, select all visible differences, or select a folder
and its descendants. Use the left/right arrows to stage a direction for
the selection; `=` means Keep different. Review planned operations to see
the concrete copy, replace and delete paths before applying. Nothing is
changed by selection, staging or preview.

Missing files are ambiguous: Review mode does not delete anything.
Mirror plans show copies and quarantined deletions separately, and
no destructive action runs without explicit confirmation.

**Tools -> Find Duplicates...** uses full-file SHA-256 hashes to find
exact-byte duplicates. It does not infer backup copies or similarity
from names, dimensions or dates. Backup relationships and protected
folders must be configured explicitly. Results default to no selected
removal and removed copies are quarantined for recovery.

Headless commands:

```text
thundercraft --cli sync-photos --left J:\Photos --right F:\Photos --mode review --json
thundercraft --cli find-duplicates --folder C:\Photos --recursive --json
thundercraft --cli apply-photo-plan --plan-id sync-... --yes --json
```

## The three switches at the top

**Slideshow**, **Faces** and **Description** sit at the top-left
of the window (where the old Workspaces/Import/Batch/Create/Send
buttons were — Batch and the rest are in the Tools menu). Each is
a switch: lit, with a tick, while it is on.

- **Slideshow** steps through the photos in the big view; click
  again (or press Esc) to stop. How long each photo stays on
  screen is set in **Tools → Settings… → Slideshow** ("Seconds
  per slide", 1–120 seconds, with 2/3/5/10/30/60-second quick
  choices; 3 seconds by default). The choice is remembered, and
  changing it mid-show applies from the photo on screen.
- **Faces** shows face boxes on the photo being viewed. While it
  is on, the **face picker** sits in the window at the top-left of
  the big photo: it says how many faces were found, and offers
  **Scan this photo for faces**, **Scan folder**, and **Draw a
  rect for a missed face** (drag the rectangle around the face;
  Esc cancels), plus the *Unrecognised* toggle. Turning Faces off
  takes the picker away with the boxes. Both the picker bar and
  the panel for the selected face have a **✕ Dismiss** button at
  their top-right to close them when finished: the panel's button
  (or Esc) closes just that panel, changing nothing about the
  face; the picker's button hides the bar (face boxes stay) until
  Faces is turned on again or Draw-a-rect is started.
- **Description** shows the photo's description strip in the big
  view. Off by default, so a large photo opens completely clear;
  arrow keys and the mouse wheel still move between photos, with
  no ‹ › arrows painted over the picture.

## Auto Describe (faces + a vision model)

**Tools → Auto Describe → Describe Folder…** (or right-click the
folder's blank space) describes every photo in the open folder
that does not have a description yet. **Describe This Photo…**
(in the Tools menu, a thumbnail's right-click menu, or the big
View's right-click menu) describes the one photo on screen,
reading the faces already recognised for it; if that photo
already has a description, it asks before replacing it.

- **Two steps per photo**, shown in a progress modal with a
  Cancel button: first *Recognizing faces*, then *Describing
  photo*. Cancelling stops after the photo in hand (its
  description is kept).
- **Faces:** a photo the face database has not seen yet is
  detected and stored (already-recognised photos are not
  rescanned). Only faces matching a person **already in the
  database** with high confidence are named — the same
  high-band rule the matcher uses, never a low-confidence
  guess, and you are never asked. The names and their boxes
  go into the prompt as JSON, so the model writes "Jack is…"
  instead of "a boy is…". Unrecognised faces are passed as
  `unknown` and described generically.
- **The prompt** also carries the photo's full path (folder
  names often say the trip, place or date) and the folder
  context file: a `context.md` (checked first) or `context.txt`
  **beside the photo**, whose contents (capped at 8,000
  characters) are included as verified facts about the photo —
  the same arrangement as Bulk-Photo-Descriptor. Put trip/event
  notes there and every photo in the folder benefits.
- **The service is yours to set** (Tools → Settings… → Auto
  Describe): local **Ollama** (address + model, nothing leaves
  the computer) or any **OpenAI-compatible** endpoint
  (address + model + API key, or the `OPENAI_API_KEY`
  environment variable). Defaults are Ollama at
  `http://localhost:11434/api/chat` with `gemma4:e4b`, and
  `gpt-4o` for OpenAI-compatible services.
- **The answer is written beside the photo** as `<stem>.txt`
  (atomically, via a temp file) and normalised so blurry /
  subjectless tags land on the first line in the canonical
  `**Blurry Photo**-8` form — good photos get no tag. The
  sidecar is the description (see below): it is ingested into
  the cache on the next folder load, and it survives a lost or
  cleared database, so a rescan never needs the model again.
- A photo that already has a `.txt` is skipped in folder runs;
  failed photos are reported in the modal and the run moves on
  (just run it again — finished photos are skipped).

## Photo descriptions (`.txt` sidecars)

If a photo has a text file with the same name beside it —
`IMG_0001.jpg` + `IMG_0001.txt` — that file **is** the photo's
description. Auto Describe (above) writes these sidecars, and so
does the companion
[Bulk-Photo-Descriptor](https://github.com/jkoornneef/Bulk-Photo-Descriptor)
script; ThunderCraft reads the same format either way. Only
`.txt` counts:
`.md` files are left out (the descriptor does not write them and
they may get too big), so a `.md` beside a photo is an ordinary
file of its own — never read, hidden, or carried along:

- The `.txt` is hidden: it never appears as its own item in the
  folder view, listings or counts. A folder-level `context.txt`
  belongs to no photo and is left alone.
- The full text is stored in the photo cache database with the
  sidecar file's stamp, so editing or deleting the `.txt` is
  picked up next time the folder opens even if the photo file
  itself is untouched.
- The leading quality tags fill the **blurry** and
  **subjectless** database fields: `**Blurry Photo**-9`,
  `**Subjectless Photo**-7`, scores 1–10 (no tag = good photo).
  Only the leading tag block counts — the words "blurry" inside
  the description body never flag a photo.
- Tiles show `Blurry 9` / `Subjectless 7` badges; the Preview
  pane (left) and Properties… (with the sidecar's file name) show
  the description with the tags removed. In the big single-photo
  View the description only shows when the **Description** switch
  at the top is on (off by default, so the photo itself is never
  covered — the switch is lit while it is on).
- **Tools → Settings…** can hide those badges: untick *Show
  Blurry badges* and/or *Show Subjectless badges* and the nudges
  disappear from tiles, the Preview pane, hover text, the big
  View and Properties (the choice is remembered). Only the badge
  goes away — the description text, the stored scores and
  searching for `blurry` / `subjectless` all still work, and
  Properties still lists the scores themselves.
- Search finds the words: type any description word (`church`,
  `Snowbirds`, `KEEPER`) in the Search box, or the quality
  words `blurry`, `blurry:8`, `subjectless`, `subjectless:8`,
  `has-description` (the Filter menu has them too). The same
  words — and the date/place/size/people words — work in the
  CLI `search`/`list` and the MCP search tool; see
  [Searching and filtering](#searching-and-filtering--one-filter-everywhere).
- Copy, move, rename, duplicate, delete, resize and convert
  keep the sidecar with its photo (renamed to the new stem,
  deleted with it). In the batch rename two-phase swap the
  sidecars travel through the temp names, so swapped photos
  never swap descriptions.

From the command line, `info`/`list` report `description`,
`description_clean`, `description_file`, `blurry` and
`subjectless` per photo.

## Face recognition (People)

Everything stays on this computer. When you turn it on (the
**People** tab at the top, or Tools → Face Recognition), the
program looks for faces in your photos **once**, remembers each
face by a compact numeric fingerprint, and stores the results in
a small database (`faces.db`) in your user profile. Photos are
never rescanned unless a file changes or you ask for a rebuild,
and moving or renaming a photo keeps its faces.

Clicking the **People** tab at the top always returns to the
all-people list (never a person's page left open), and so does
the **People** heading and the **‹ Back to all people** button on
a person's page — each lands at the top of the list.

- **Teach it people.** Open a photo, turn on the **Faces** switch
  at the top (lit while it is on; there is no toolbar floating
  over the photo any more), and click a face box to name it
  (clicking ✓/✗ confirms or rejects a suggestion). Or use
  **+ Add person** on the People page.
  In the naming panel, while the name box is still empty, your
  **last four people picked this session** show as **Recent:**
  quick picks — click one to name the face without typing.
  Start typing and they clear away, replaced by the matching
  names. Picking a person there, confirming a suggestion, or
  adding a new person closes the panel straight away (a date
  question still keeps it open until you answer it), and
  confirming one face of a group photo no longer turns the
  other faces' correct suggestions unknown — matching re-scores
  them and keeps them.
  Missed a face? **Draw a rect for a missed face** in the face
  picker in the window (or **Add a missed face…** on the big
  photo's right-click menu) lets you draw the box.
- **Suggestions, never auto-confirmations.** Once a person has a
  few confirmed photos, matching proposes who is who across the
  archive. Strong matches appear in the viewer; the rest wait in
  that person's **Review suggestions** tab. A persistent right-side
  action panel chooses **Correct** (confirm as this person),
  **Stranger — ignore** (ignore for every person),
  **Someone else** (assign to a chosen person), or **Not a face**
  (hide a false detection). Clicking a thumbnail applies the active
  mode immediately; **Open photo** opens it for inspection instead.
  **Apply to all (count)** applies the active mode to the entire
  current person's queue. Individual and batch actions can be undone.
  The right panel also offers **Oldest first**; leave it off to sort
  by match strength.
  An ignored stranger is hidden by default, but turn
  **Unrecognised** on in its original photo's Faces bar to find it
  again there: **Unignore (show again)** — or naming it — learns
  it later, exactly the “company photo, learn a teammate months
  later” case. (In the big View, rejecting a single suggestion
  still teaches it “never this person for this face”.)
- **Children growing up.** Photo dates sharpen matching (a 2014
  face is compared mostly with 2014 faces), a birth year helps
  more, and each person may have **eras** (Infant, Child, Teen…)
  — one person with labelled chapters, fine-tuned by dragging
  their segments on the timeline or using **Edit** for exact dates.
  Open **Manage eras** for adding, renaming, deleting or proposing
  eras; proposals are only saved when you accept them. The
  **Filter by era** dropdown in Gallery filters confirmed faces;
  it does not filter Review suggestions. Matching combines a person's
  eras into that person's one score first — a face matching
  both the Child and Teen eras moderately counts for the
  person as a whole, not as two weak rivals — with each extra
  era at half weight, so corroboration helps (0.50 + 0.50
  counts as 0.63) without inflating to certainty. If a photo's date disagrees
  with the era you file it under, you'll be asked whether to fix
  the photo date instead. The coverage timeline on a person's
  page shows which years still need a few labels.
- **Modes you can see at a glance.** The People page's
  **Known people / Discover unknowns** and a person's **Gallery /
  Review suggestions** are filled icon tabs like Manage/View/Map
  (the current one filled and underlined), and only one body
  shows at a time: Discover hides Known people entirely while it
  groups recurring unnamed faces (“Who are these?”) so a new
  family member can be named across dozens of photos at once.
  Clicking a known person's thumbnail opens their page (the Open
  button does the same); **Photos in Manage** goes to the folder
  view showing only that person's photos, with a banner there
  naming the filter and a way to clear it. On a person's page,
  **Person details** holds Rename, birth/active dates, Hidden, Merge
  and Remove person; unsaved changes are indicated in its header.
  The date graph appears above Gallery and Review suggestions.
  Confirmed faces in Gallery are newest first; undated faces follow.
- **Your old hand-sorted folders** can be imported (Face
  settings → *Import people from folders*): each subfolder
  becomes a person and its crops become starting examples.
- **Names in file metadata (optional, off by default):** with
  write-back on, confirmed names are written as XMP regions in
  sidecar `.xmp` files (the Metadata Working Group format), and
  existing sidecars from other programs can be read back in.
  The command-line/MCP `info` output also reports each photo's
  confirmed `people`, so the bulk description tool can reuse the
  names instead of duplicating them.
- **Gallery face actions:** Gallery cards have an **Actions…** control
  that opens a persistent right-side panel. Choose **Open**,
  **Set representative**, **Flag low quality**, or **Move**. In Move
  mode choose **Unknown**, **Not a face**, a person, or a person and
  era, then click thumbnails to apply it immediately. **Unknown** and
  **Not a face** moves are reversible with Undo.
  The thumbnails remain upright even for photos with EXIF orientation:
  face indexing and thumbnail crops use the same displayed-pixel
  orientation as the full photo.
- **Removing:** on a person's page, each face photo has a
  **Remove** button on hover and in its **⋯** menu beside Open
  (the same menu holds representative and quality actions):
  it takes just that face off the person — the photo
  itself is untouched, the face stays as an unrecognised
  unknown, and Undo (Ctrl+Z) brings the assignment back. Every
  card in the People list likewise has a **Remove** button
  (and each person's page has Remove person…), so a duplicate
  entry — a second Darlene with 0 faces, a stray “Maya (demo)”
  — can be removed where it sits. The confirmation offers
  *remove person & faces* (the person, their face rects,
  fingerprints, thumbnails, eras and links are removed; your
  photo files are never touched) or *unlink only* (the faces
  stay, as unrecognised unknowns). Face settings → *Delete all
  face data* removes everything for everybody.

The detector and face fingerprinting are built in (no downloads
needed); every stored face records which model made its
fingerprint, so models can be swapped later with a background
re-embed from the originals. Try it without touching your real
photos: launch with `--faces-demo` for a synthetic family album,
or `--faces-person-demo` to land on one person's page.
Finding faces is two stages: on photos over 2000px the search
runs on a scaled-down copy (1600px long edge) with a fast
averaging shrink, and each box found there is scaled back up
so quality and recognition always use the full-size pixels.
Photos are rotated by their stored orientation before any
search, so sideways phone photos are searched upright.

**The main finder is YuNet, a small trained neural network:**
it looks for the face pattern itself rather than skin colour,
so lighting, shade, strong colour casts and skin tones from
fair to deep are all handled the same way, and skin-coloured
objects (hands, legs, wood panelling) are not mistaken for
faces. YuNet also returns the measured eye, nose and mouth
points of each face, and those points — not guesses from the
box — are used to line the face up for its fingerprint. It runs
on the whole photo **and** on overlapping tiles of big photos,
so small or distant faces in group shots get a close look too.
How sure YuNet must be before it boxes a face is the **Face
finder confidence** slider in Face recognition settings (lower
finds more, higher is stricter); it applies to photos scanned
afterwards — use *Re-embed everything from originals* to redo
already-scanned photos with a new value. The model file
(about 228 KB) is embedded in the program; `--faces-check`
reports whether it loaded, how many faces it found, and the
confidence of each box. If the model ever cannot load, the
two older finders below still run on their own.

**Skin tones:** the older built-in finder looks for skin-like
*colour ratios*, not an absolute brightness, so fair, medium,
brown and deep skin in ordinary light are all looked for the
same way (an earlier version demanded a minimum brightness
that deep skin in good light could fail). That colour test is
still only a fallback behind YuNet now, and on its own it can
miss faces in deep shade, under strongly coloured light, or
very washed-out; beige walls are deliberately excluded from it
so a head against one does not merge into the wall. Warm wood panelling
is the hard case — its colour ratios pass the skin test, so a
face against it used to merge into the panelling and vanish,
while bare legs and clasped hands (no eyes, but very
face-shaped) were boxed as faces. The finder now opens the
skin mask to break thin bridges to such backgrounds, requires
a larger blob to contain a dark eye/mouth hole before calling
it a face, and rescues a merged face from its eyes and mouth
when the outline is gone, so the Asian and Caribbean crew
portraits used as tests find the one face in each.

**A second algorithm (Haar cascade):** patching the colour
test only goes so far — shade and coloured light can move skin
colours out of the test's window entirely — so the finder also
runs a completely different, colour-blind algorithm: a
trained Viola–Jones Haar cascade (the classic frontal-face
cascade, embedded in the program) scanned over the photo at
many sizes. It looks for the light/dark pattern of a frontal
face (darker eye band, lighter nose bridge and cheeks) rather
than any particular colour, so it can find a face the colour
test misses; on the crew portraits it independently clusters
the frontal and tilted faces, while planes, church pews and
text produce no clusters. It is frontal-only — a strongly
turned head still relies on the skin finder — so all the
finders run together and overlapping boxes are merged into one
face (YuNet's box and measured points win), and
`--faces-check` reports how many faces each finder contributed.
Anything still missed can be boxed by hand with **Draw a rect
for a missed face**. Once
a face is found, telling people apart compares the pattern of
the face with its own brightness level removed, so that step
does not favour one tone over another.

**Finding dark-looking skin (`deep-skin`):** each scanned face
also has its skin tone *as it appears in the photo* measured
(median brightness of its skin pixels) and stored as a band —
fair, medium, brown or deep. Type `deep-skin` in the Search
box (or pick **Brown/deep skin tone faces** in the Filter
menu, which starts a background face scan of the folder) to
show only photos with a brown-or-deep-toned face; narrower
words are `skin-tone:deep`, `skin-tone:brown`,
`skin-tone:medium` and `skin-tone:fair`. Photos must have been
scanned for faces first (folders indexed before this was
added are re-detected once on their next scan), and
`--faces-check <photo>` prints each face's band. This is a
visible tone in the pixels, deliberately *not* a race,
ancestry or nationality label — skin darkness in a photo
cannot tell who is African-American (or any other
identity): deep tones occur in many backgrounds, people of
African ancestry can have any tone, and strong shade or
coloured light shifts the measured band, so treat matches as
“dark-looking skin in this photo” and misses accordingly.

`thundercraft --faces-check <photo>` times the stages and
prints the boxes found (numbers only, the photo is not shown)
— handy when a search seems slow or finds nothing.

ThunderCraft follows the ArtCraft pattern: the same photo jobs are
available in the window, from a headless command line, and through an
MCP server for AI helpers. Transforms write **new files by default**
(originals are kept); add `--in-place` to replace them. Delete always
needs an explicit yes.

## Command line

Run `thundercraft --cli help` for the full list. The short version:

```text
thundercraft --cli list "C:\Photos\Camera Roll" --json
thundercraft --cli search --query church --taken-to 2024 --json
thundercraft --cli info IMG_001.jpg
thundercraft --cli rotate a.jpg b.jpg --degrees 90 --out-dir .\fixed
thundercraft --cli flip a.jpg --axis horizontal
thundercraft --cli mirror a.jpg
thundercraft --cli resize *.jpg --width 1200 --out-dir .\small
thundercraft --cli crop *.jpg --left 0.1 --top 0.1 --right 0.9 --bottom 0.9 --out-dir .\cropped
thundercraft --cli crop *.jpg --ratio 16:9 --out-dir .\framed
thundercraft --cli straighten *.jpg --angle -4 --out-dir .\level
thundercraft --cli straighten *.jpg --line-angle 3 --mode horizontal --no-crop
thundercraft --cli convert *.jpg --format png --out-dir .\png
thundercraft --cli rename *.jpg --template "Photo_###" --dry-run
thundercraft --cli copy a.jpg b.jpg --to D:\Backup
thundercraft --cli duplicate a.jpg
thundercraft --cli delete old.jpg --yes
thundercraft --cli run a.jpg --cmd rotate --params '{"degrees":90}' --out fixed.jpg
thundercraft --cli batch --actions grade.json --in .\raw --out .\graded
thundercraft --cli tools
```

Notes:

- `--cli` may be dropped: `thundercraft list …` works too, and a copy
  of the program renamed `thundercraft-cli` always behaves as the CLI.
- `--dry-run` on rename/copy/move/duplicate/delete/transforms only
  reports what would happen.
- Rename templates: `*` is the original name, each run of `#` is the
  padded counter (`Photo_###` → `Photo_001`); `{n}`, `{n:03}`,
  `{name}`, `{ext}`, `{YYYY}`, `{MM}`, `{DD}`, `{Width}`, `{Height}`
  also work. Or use `--prefix TEXT`.
- `batch` action files are JSON lists such as
  `[{"cmd":"rotate","degrees":90},{"cmd":"resize","width":1200}]`
  or `{"cmd":"rotate","params":{"degrees":90}}` entries. `crop`
  (pixels, fractions, `rect`, or `ratio`) and `straighten`
  (`angle`, or a line with `mode`) are batch/run actions too.
- Add `--json` anywhere for machine-readable output.
- `search` (and filters on `list`/`batch`) share the window's
  Search language — see
  [Searching and filtering](#searching-and-filtering--one-filter-everywhere).
  The default database source answers from `photo_cache.db`
  (override with `--db` or `THUNDERCRAFT_CACHE_DB`), which is
  how CoraCortex queries live through the CLI without MCP
  running and without ingesting a copy into its own database.

## MCP server

Start it (stdio, the usual way MCP clients launch servers):

```text
thundercraft --cli mcp
```

Most MCP clients take settings like this (Claude Desktop, Cursor,
Windsurf, …) — use the full path to your `thundercraft.exe`:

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

Tools exposed: `thundercraft_list_folder`, `thundercraft_search_images`, `thundercraft_get_info`,
`thundercraft_rotate_images`, `thundercraft_flip_images`,
`thundercraft_resize_images`, `thundercraft_crop_images`,
`thundercraft_straighten_images`, `thundercraft_convert_images`,
`thundercraft_rename_images`, `thundercraft_copy_images`,
`thundercraft_move_images`, `thundercraft_duplicate_images`,
`thundercraft_delete_images` (needs `confirm: true`),
`thundercraft_batch_actions` and `thundercraft_server_info`.

Optional HTTP transport (loopback only unless `--allow-remote` and a
`THUNDERCRAFT_MCP_BEARER_TOKEN` environment variable are set):

```text
thundercraft --cli mcp --transport http --bind 127.0.0.1:8787
```

That serves `POST /mcp` plus `GET /health`.

## Live window control channel

Launch the window with `--control` (optionally `--control-port N`,
default 8791) and helpers can ask the running window for its folder,
selection and basket over loopback HTTP at `/health` or JSON-RPC at
`/mcp` — the same tools as the MCP server, with live window status
included in `thundercraft_server_info`.

In the window itself, **Tools → Automation: CLI and MCP…** shows these
instructions and a copyable settings snippet.

## Building

```text
cargo build
cargo test
```

## What's in this repository

Check in only the program itself:

- `src/` — the Rust source code
- `Cargo.toml` and `Cargo.lock` — the project and its exact
  dependency versions
- `README.md` and `.gitignore`

Leave out everything personal or generated: build leftovers in
`target/`, screenshots in `shots/`, the photo cache database, saved
settings files, logs, and any of your own photos or description
sidecars. The `.gitignore` already keeps those out; run
`git status` before committing and give the list a quick glance.
