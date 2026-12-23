# daw-ai

An LLM-native DAW built in Rust (formerly daw-cli). Open-source, keyboard-driven, LLM-friendly.

## Architecture

Cargo workspace:

- `crates/daw-core` — audio engine, mixer, sequencer, project format, analysis (no UI or device-I/O deps)
- `crates/daw-io` — host glue: audio/MIDI devices, capture, guitar monitor, user config
- `crates/daw-gpui` — desktop GUI (gpui)
- `crates/daw-tui` — terminal UI (ratatui)
- `crates/daw-mcp` — stdio MCP server for agents
- `crates/daw-clap-testplug-*` — CLAP plugins used only as test fixtures

**Do not add TUI or I/O dependencies to `daw-core`.** The compiler enforces this.

## Running

Run `./fetch-assets.sh` (or put any GM soundfont at `assets/GeneralUser.sf2`) before first run.

```bash
cargo run                          # new project (TUI)
cargo run -- my-song.daw.json     # open existing (TUI)
cargo run -- --gui                 # GPUI desktop frontend
./run-gui.sh                       # GPUI under XWayland (resizable, decorated window on GNOME/Wayland)
```

On GNOME/Wayland a native `--gui` window is borderless and non-resizable (gpui 0.2.2
server-decoration limitation); `./run-gui.sh` runs it under XWayland for a normal
resizable window. It passes args through (`./run-gui.sh my-song.daw.json`).

### Composing music

Read the current project and use native MCP edits by default. Prefer one
`compose` call for related drum, bass, chord and melody parts. It takes
one-based inclusive display bars, unlike the zero-based clip tools. Supply
guide tracks first. Use `replace: true` only where the musician intends to
replace material. In live mode use the observed revision and a unique operation
ID. For precise changes use the granular tools or `edit_batch`. Keep the
`.daw.json` project directly editable. Avoid intermediate generator scripts
such as `compose.py` unless requested or needed for work the tools cannot
express. See [the composition API](docs/compose.md).

### MCP server

`cargo run -p daw-mcp -- my-song.daw.json` starts a stdio MCP server over one
project file (granular edit tools + `listen` rendering/analysis). `.mcp.json`
registers it for Claude Code sessions in this repo; combine with the GUI's
JAM mode for live round-trips.

Beyond `listen`, the server exposes perceptual "ears" and Music-CI tools —
`analyze_mix`, `analyze_arrangement`, `analyze_groove`, `diff_project`,
`snapshot`/`check`. See `docs/analysis-and-ci.md` for which tool to reach for.

Sound design from words runs on Surge XT (free CLAP synth, `surge-xt` deb):
`find_patches` → `load_patch` → `describe_sound` → `shape_sound` →
`audition_sound`, plus `print_sound` and `sound_history`/`revert_sound`
(see "Designing sounds" in `docs/analysis-and-ci.md`).

## Shared sessions and verification

Use `target/debug/daw-mcp --list-sessions`, then explicitly select a running
session with `--session <socket>`. Read the current revision before edits;
validated batches are one shared undo step. A failed live connection must not
silently fall back to file editing. File-based MCP remains available offline.
See [Live collaboration](docs/live-collaboration.md) for the protocol and limits.
For Live MCP jamming (Antigravity / Claude / ChatGPT talking directly to your
open `daw-ai` window via `daw-mcp --live`, in-process guitar clock lock,
bar-boundary `jam_horizon_edit`, and the passive GPUI Live Log bar), see
[Live MCP jamming](docs/near-live-jam.md).

Set `DAW_REQUIRE_TEST_ASSETS=1` for soundfont-required checks. FFmpeg with
libmp3lame is required for MP3 tests/export. Diagnostics do not establish musical
quality; use the musician's own listening feedback and ratings.

## Testing

```bash
cargo test --workspace            # unit tests
bash scripts/check.sh             # build, MCP protocol check, tests, clippy (as CI)
cargo test -p daw-core smoke_plays_note -- --ignored --nocapture  # audio smoke test (needs speakers)
```

## Key files

- `crates/daw-core/src/project/mod.rs` — all data types (Project, Track, Pattern, Note)
- `crates/daw-core/src/audio/engine.rs` — cpal + rustysynth audio engine
- `crates/daw-core/src/sequencer/engine.rs` — BPM clock, pattern → AudioEvent
- `crates/daw-tui/src/app.rs` — App state, Tab enum
- `crates/daw-tui/src/views/` — one file per tab

## Project file format

Projects are `.daw.json` files. Fully human- and LLM-editable. See `docs/project-format.md` for the schema.

## Keybindings

| Key | Action |
|-----|--------|
| `1`–`5` | Switch tab |
| `Space` | Play / Pause |
| `+` / `-` | BPM up / down |
| `Ctrl+S` | Save project |
| `q` | Quit (auto-saves) |
