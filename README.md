# ThunderCraft
Imageviewer similar to ACDSee 2020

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
photo-description sidecars, and face recognition.

## Continuing development in Craft Anything

This repository folder is a Craft Anything project
(`craft.json`: project `ACDSeeUltimate2020`, status `ready`,
Rust + egui stack, target ACDSee Ultimate 2020). `app/` holds the
Rust application; `capture/`, `checks/`, `inbox/`, `pinned/`, and
`investigation.cany/` hold its study data. Those Craft Anything
data files are local working data excluded from Git by `.gitignore`
— keep them on this machine to resume the same project.

> **Two copies exist on this machine.** `D:\code\Craft Anything`
> holds a second copy of this same project (status `building`);
> `D:\code\ThunderCraft` is the Git checkout (status `ready`).
> Continue development in the Git checkout so changes land in the
> repo, and treat the other folder as a stale copy.

### Open it in the Craft Anything app

1. Craft Anything is installed at
   `C:\Program Files\Craft Anything\craft-anything.exe`. Its CLI
   (`craft-anything-cli.exe`, v0.6.1) sits beside it but is **not on
   `PATH`** — call it by full path, or add that folder to `PATH`.
2. `craft-anything-cli doctor` reports healthy on this machine:
   GitHub Copilot, Ollama, and OpenCode backends answer, and the
   Chromium engine (Chrome) is found. Agents are installed but not
   "connected" (`setup`) — the app works through Settings → AI
   regardless; `--backend "GitHub Copilot"` selects one for CLI runs.
3. In the app, open project `ACDSeeUltimate2020` from
   `D:\code\ThunderCraft` (add `D:\code` under Settings → General →
   project folders if it is not listed). No `--existing` question
   is needed: the folder already holds a project, so Craft Anything
   keeps its saved target, settings, and stack, and your prompt
   becomes a follow-up.
4. Describe the next change in the project's prompt box. Approve
   commands as needed — Craft Anything asks before running a new
   kind of command such as `cargo`.

### Continue from the CLI

```powershell
& "C:\Program Files\Craft Anything\craft-anything-cli.exe" rebuild - "Describe the next change" --continue-in "D:\code\ThunderCraft" --backend "GitHub Copilot"
```

To resume where the last run stopped instead (the request is
ignored), add `--resume`. Useful checks:

```powershell
& "C:\Program Files\Craft Anything\craft-anything-cli.exe" project-show --project "D:\code\ThunderCraft" --limit 5
& "C:\Program Files\Craft Anything\craft-anything-cli.exe" project-list
& "C:\Program Files\Craft Anything\craft-anything-cli.exe" ai list
```

If you clone only the Git source (no `craft.json` data), create the
project around the existing code instead:

```powershell
& "C:\Program Files\Craft Anything\craft-anything-cli.exe" rebuild - "Describe the next change" --project-folder "D:\code\ThunderCraft" --existing edit
```

Clean room mode (the default) does not read the original target's
internals; Deep mode (`--deep`) is required for tools that inspect
local files and executables. Because ThunderCraft's own source is
already here, continuing development normally means editing `app/`
in place rather than rebuilding the application from captures.
