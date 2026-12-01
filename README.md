# `daw-ai` Website Showcase Bundle

Self-contained playable showcase of 5 original music production workflows built with `daw-ai` and verified via `daw-mcp`.

## Included Examples

| # | Track | Angle | Key / Meter / BPM | Audio |
|---|---|---|---|---|
| 01 | **Blue Neon Express** | Frontier-model expressive jazz MIDI | D minor · 4/4 · 216 → 168 BPM | `01-jazz-midi/midnight-express.mp3` |
| 02 | **Harbor Glass** | Arranging around an imported rubato audio track | E minor · 6/8 · 92 BPM (ramped) | `02-audio-arrangement/before-seed.mp3` / `after-arranged.mp3` |
| 03 | **Solar Drift** | CLAP sound design (`Surge XT` × 4, `Room Reverb`, `Selene`) + EDM drop | A minor / C major · 4/4 · 124 BPM | `03-clap-electronic/solar-drift.mp3` |
| 05 | **Glass Meridian** | Surgical Before→After mix & arrangement rescue + `diff_project` | A minor · 5/4 · 108 BPM | `05-mix-rescue/before-rough.mp3` / `after-rescued.mp3` |
| 06 | **Shibuya Voltage** | Minimal & dub techno (`Rubber Bass`, `FM Pluck`, `Detroit Minor Stab`) | F# minor · 4/4 · 136 → 138 BPM | `06-rave-techno/shibuya-voltage.mp3` |

## Preview Locally

Open `showcase/index.html` directly in a browser, or serve the folder over HTTP:

```bash
python3 -m http.server -d showcase 8080
```

Website integrations can consume `showcase/examples.json` directly (all prompts, durations, verified `daw-mcp` metrics, diagnostic reports, and `diff_project` output are structured there).

## Open or Re-render Any Project

From the repository root:

```bash
# Open in the desktop GUI
./run-gui.sh showcase/01-jazz-midi/midnight-express.daw.json

# Regenerate any track + daw-mcp verification
python3 showcase/01-jazz-midi/compose.py
```
