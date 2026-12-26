# Live MCP Mode (`daw-ai` + Antigravity / Claude / ChatGPT)

Talk or type directly in **Antigravity**, **Claude**, **Codex**, or **ChatGPT** (using their built-in voice dictation or chat) while `daw-ai` is open. The chat agent connects over `daw-mcp --live`, reads your live transport/bar/BPM/guitar clock, applies musical edits silently onto future bars without interrupting audio, records and commits your guitar takes, and streams every prompt and change into `daw-ai`'s **Live Log** bar.

No external Whisper binary, no extra sidecar terminal, and no separate LLM API key are required.

## 1. Prerequisites

- Soundfont at `assets/GeneralUser.sf2` (`./fetch-assets.sh`).
- FFmpeg with `libmp3lame` on `PATH` for MP3 export.
- From source, build the desktop app and MCP server (the Ubuntu package has both):

```bash
cargo build --bins -p daw-ai -p daw-mcp
```

## 2. Connect Your Chat App (`daw-mcp --live`)

Register `daw-mcp` in your MCP client. **Settings (`Ctrl+,`) → MCP Configuration** copies this entry with the right path filled in:

```json
{
  "mcpServers": {
    "daw": {
      "command": "/path/to/daw-ai/target/release/daw-mcp",
      "args": ["--live"]
    }
  }
}
```

- **Antigravity / Claude Desktop / ChatGPT Desktop:** Add the snippet above to your MCP servers config.
- **Claude Code:** Picks up `.mcp.json` in this repo automatically.
- **Codex:** Add the server to `~/.codex/config.toml`, with `args = ["--live"]` under `[mcp_servers.daw]`.

## 3. Running a Live Jam Session

1. **Launch `daw-ai`:**
   ```bash
   ./run-gui.sh my-jam.daw.json
   ```
   `daw-ai` automatically binds its live session Unix socket (`$XDG_RUNTIME_DIR/daw-ai/<pid>-0.sock`).

2. **Open the `Live Log` bar (optional — also auto-opens on first MCP call):**
   Click **`Live Log`** in the top-right transport bar to see:
   - Live status pills (`LIVE · ON`, `MCP · READY` / `MCP · ACTIVE`, `IN · IDLE` / `IN · ARMED` / `IN · REC`, live guitar `CLOCK · LOCK <BPM>`).
   - All live settings (transport state, key/scale/time signature, loop region, armed audio input device/channel, `Hot-Reload`, bridge, and socket name).
   - A live scrolling log of what you asked in chat (`CHAT`) and every edit, horizon update, recording, checkpoint, and save (`EDIT`, `HORIZON`, `REC`, `SAVE`, `HIST`, `ERR`).

3. **Arm your guitar track (if recording live audio):**
   - Select or add an **Audio** track, pick your interface (e.g., Behringer UMC404HD, Mono 1), and click **`⏺ Rec` once** (`⏺ Armed`).
   - While armed, `daw-ai` tracks your live guitar tempo and downbeat in pure Rust (`LiveClockEstimator`) — no extra processes needed.
   - **Experimental:** starting a recording on your guitar's downbeat has had little testing with real instruments. If it starts in the wrong place, ask the agent to record with `lock_to_guitar_clock: false`, which uses the normal count-in.

4. **Talk to Antigravity / Claude / ChatGPT:**
   - *"Check `jam_status` and bring in a 110 BPM dusty boom-bap drum beat and warm bass while I record guitar."* → agent calls `jam_record_start` (auto-locks to your guitar downbeat when locked, or uses a 1-bar count-in).
   - *"Switch the drums to half-time on the next bars, drop the hats, and add Rhodes chords in A minor."* → agent calls `jam_horizon_edit` (silently writes future bars `current_bar + 1..` while playback keeps rolling with zero glitches).
   - *"Stop recording and tighten the bass to match the guitar take I just played."* → agent calls `jam_record_stop` (commits the WAV clip, saves `"pre-stop"` checkpoint, flushes `.daw.json`) and then `follow_audio_take` / `extract_groove`.
   - *"Export MP3"* or click **File → Export MP3** in `daw-ai`.

## 4. Live MCP Tools Reference

| Tool | Purpose |
|---|---|
| `jam_status` | Single-call snapshot of live playback state, current bar, safe future horizon bars, armed recording phase, live guitar BPM clock lock, tracks, and recorded audio clips. |
| `jam_horizon_edit` | Atomically apply `ComposeHorizon` parts, track mix tweaks, and/or tempo changes onto future bars while rolling, logging your `prompt` in the GUI `Live Log` bar and auto-saving `.daw.json`. |
| `jam_record_start` | Save `"jam-start"` checkpoint and trigger `ScheduledStartRecording` with optional backing parts dropped in on beat 1 (auto-locks to guitar downbeat clock when locked; experimental). |
| `jam_record_stop` | Save `"pre-stop"` checkpoint, stop recording, wait for the WAV clip commit, flush `.daw.json`, and return the new `audio_clips` entry. |
| `jam_log` | Post a chat prompt or status note directly to `daw-ai`'s `Live Log` bar. |

All standard `daw-mcp` tools (`compose`, `edit_batch`, `follow_audio_take`, `extract_groove`, `transcribe_audio_clip`, `listen`, `analyze_mix`, `shape_sound`, `save_version`, `undo`/`redo`) also work live and automatically stream into the `Live Log` bar.
