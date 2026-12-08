# ThunderCraft — photo descriptions, command line and MCP

## Photo descriptions (Bulk-Photo-Descriptor sidecars)

If a photo has a text file with the same name beside it —
`IMG_0001.jpg` + `IMG_0001.txt`, as written by the descriptor —
[Bulk-Photo-Descriptor](https://github.com/jkoornneef/Bulk-Photo-Descriptor)
— that file **is** the photo's description. Only `.txt` counts:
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
  pane (left), the big single-photo View (caption strip at the
  bottom) and Properties… (with the sidecar's file name) show
  the description with the tags removed.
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
  `has-description` (the Filter menu has them too).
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

- **Teach it people.** Open a photo, press **Faces**, and click a
  face box to name it (clicking ✓/✗ confirms or rejects a
  suggestion). Or use **+ Add person** on the People page.
  Missed a face? **+ Add a missed face** lets you draw the box.
- **Suggestions, never auto-confirmations.** Once a person has a
  few confirmed photos, matching proposes who is who across the
  archive. Strong matches appear in the viewer; the rest wait in
  that person's **Review suggestions** tab, where you untick the
  wrong ones and commit. Rejecting a suggestion teaches it
  “never this person for this face”.
- **Children growing up.** Photo dates sharpen matching (a 2014
  face is compared mostly with 2014 faces), a birth year helps
  more, and each person may have **eras** (Infant, Child, Teen…)
  — one person with labelled chapters, fine-tuned by dragging
  their segments on the timeline. If a photo's date disagrees
  with the era you file it under, you'll be asked whether to fix
  the photo date instead. The coverage timeline on a person's
  page shows which years still need a few labels.
- **Discover mode** groups recurring unnamed faces (“Who are
  these?”) so a new family member can be named across dozens of
  photos at once. Known-people mode (the default) hides unknowns.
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
- **Deleting:** Face settings → *Delete all face data* removes
  people, faces and fingerprints (never your photos). Per-person
  deletion is on each person's page.

The detector and face fingerprinting are built in (no downloads
needed); every stored face records which model made its
fingerprint, so models can be swapped later with a background
re-embed from the originals. Try it without touching your real
photos: launch with `--faces-demo` for a synthetic family album,
or `--faces-person-demo` to land on one person's page.

ThunderCraft follows the ArtCraft pattern: the same photo jobs are
available in the window, from a headless command line, and through an
MCP server for AI helpers. Transforms write **new files by default**
(originals are kept); add `--in-place` to replace them. Delete always
needs an explicit yes.

## Command line

Run `thundercraft --cli help` for the full list. The short version:

```text
thundercraft --cli list "C:\Photos\Camera Roll" --json
thundercraft --cli info IMG_001.jpg
thundercraft --cli rotate a.jpg b.jpg --degrees 90 --out-dir .\fixed
thundercraft --cli flip a.jpg --axis horizontal
thundercraft --cli mirror a.jpg
thundercraft --cli resize *.jpg --width 1200 --out-dir .\small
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
  or `{"cmd":"rotate","params":{"degrees":90}}` entries.
- Add `--json` anywhere for machine-readable output.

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

Tools exposed: `thundercraft_list_folder`, `thundercraft_get_info`,
`thundercraft_rotate_images`, `thundercraft_flip_images`,
`thundercraft_resize_images`, `thundercraft_convert_images`,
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

The Rust application lives in this `app/` directory of the
repository. Check in only the program itself:

- `src/` — the Rust source code
- `Cargo.toml` and `Cargo.lock` — the project and its exact
  dependency versions
- `README.md` and `.gitignore`

Leave out everything personal or generated: build leftovers in
`target/`, screenshots in `shots/`, the photo cache database, saved
settings files, logs, and any of your own photos or description
sidecars. The `.gitignore` files (repository root and this
directory) already keep those out; run `git status` before
committing and give the list a quick glance.

Licensed under the MIT License — see the repository-root `LICENSE`.
