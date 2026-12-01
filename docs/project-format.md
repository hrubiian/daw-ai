# The `.daw.json` project format

Expanded spatial returns and their backward-compatible defaults are described
in [Creative effects](creative-effects.md).

Every daw-ai song is one human-readable JSON file — open it in a text
editor, diff it in git, or let an LLM rewrite it (with the GUI's JAM mode
on, edits hot-reload into the running app). All fields are
serde-defaulted: files from older versions always load.

```jsonc
{
  "version": "0.1",
  "project": { "name": "Demo", "bpm": 126.0, "time_signature": [4, 4],
               "key": "B", "scale": "minor", "swing": 0.12,
               "metronome": false, "humanize": 0.0 },
  "nam_capture": "models/amp.nam", // optional default for offline reamping

  "tracks": [{
    "id": "t1", "name": "Drums", "type": "drum",   // drum | melodic | audio  ← key is "type" (not "track_type")
    "instrument": { "type": "soundfont", "preset": 0, "bank": 128 },
    //            | { "type": "sampler", "pads": [{ "pitch": 36, "path": "kick.wav", "gain": 1.0 }] }
    //            | { "type": "audio_file", "path": "loop.wav" }  // audio tracks; a non-empty path plays once from 0 s like a clip (prefer audio_clips)
    //            | { "type": "clap", "uid": "c1", "path": "/usr/lib/clap/X.clap",
    //                "id": "org.x.y", "state": "<base64>", "params": { "17": 0.42 } }
    "volume": 0.8,            // 0..2 (1.0 = unity)
    "pan": 0.0, "muted": false,
    "patterns": ["p1"],
    "effects": { "reverb": 0.2, "send_delay": 0.1,        // sends to the shared buses
                 "cutoff": 1.0, "drive": 0.0, "eq_low_gain": 0.0, /* … */ },
    "modulators": [],          // per-track LFOs -> cutoff/resonance/volume/pan
    "clap_fx": []              // CLAP insert chain (same slot shape as the instrument)
  }],

  "patterns": [
    { "type": "step", "id": "p1", "name": "Beat", "steps": 16, "gate": 0.5,
      "rows": [{ "name": "Kick", "pitch": 36, "vel": 100,
                 "steps": [1,0,0,0, 1,0,0,0, 1,0,0,0, 1,0,0,0] }] },
      // steps are 16th notes: 0 = off, 1 = on at row vel, 2..127 = explicit velocity
      // 32 steps = a 2-bar pattern
    { "type": "piano_roll", "id": "p2", "name": "Bassline", "bars": 1,
      "ticks_per_bar": 480,
      "notes": [{ "pitch": 47, "tick": 60, "duration": 50, "vel": 118 }] }
  ],

  "arrangement": [ { "track": "t1", "pattern": "p1", "bar": 0, "len_bars": 4 },
                   { "track": "t2", "pattern": "p2", "bar": 2, "offset_ticks": 240 } ],
  // len_bars stretches a clip; the pattern loops to fill.
  // offset_ticks (default 0) starts a clip off the bar line: 480/bar, so 240 =
  // half a bar, 120 = one beat. Absolute start = bar*480 + offset_ticks.

  "audio_clips": [ { "track": "t3", "path": "recordings/take-p1.wav",
                     "start_sec": 4.0, "offset_sec": 0.012, "len_sec": 8.0, "gain": 1.0 } ],

  "returns": { "reverb": { "gain": 1.0, "room_size": 0.6, "damping": 0.4, "width": 1.0 },
               "delay":  { "gain": 1.0, "time_ms": 310, "feedback": 0.3 } },

  "loop_region": { "start_bar": 0, "end_bar": 4, "enabled": false,
                   "punch_in": false, "punch_out": false }
}
```

Timing: 120 ticks per quarter note; step-grid steps are always 16th notes
(30 ticks). A bar's length follows `time_signature` (numerator 1–16,
denominator 2, 4, 8 or 16): 480 ticks in 4/4, 360 in 3/4 or 6/8, 840 in 7/4.
Piano-roll `ticks_per_bar` must match it; the MCP `set_time_signature` tool
updates it for you (the desktop app has no meter control yet). Optional `tempo_changes` add tempo points along the
song, e.g. `[{"tick": 1920, "bpm": 140.0}, {"tick": 3840, "bpm": 160.0, "ramp": true}]`
(a ramp glides from the previous point; BPM 20–400). The authoritative schema is the serde model in
`crates/daw-core/src/project/mod.rs`. See [Live collaboration](live-collaboration.md) for validation and persistence.

## Expressive sampler pads

The optional `variants` field adds velocity layers and alternate takes to a pad:

```json
{
  "pitch": 38,
  "path": "samples/snare-base.wav",
  "gain": 1.0,
  "variants": [
    {"path": "samples/snare-soft-1.wav", "min_velocity": 1, "max_velocity": 63},
    {"path": "samples/snare-soft-2.wav", "min_velocity": 1, "max_velocity": 63},
    {"path": "samples/snare-hard-1.wav", "min_velocity": 64, "max_velocity": 127}
  ]
}
```

Different ranges select different attacks/timbres. Identical ranges rotate takes
in their saved order, independently for each layer. Note velocity still controls
loudness. Optional per-variant `gain` (default 1, range 0–2) multiplies pad gain.
Ranges must be disjoint or identical, within 1–127; each pad supports at most 32
variants. Uncovered velocities use the original `path`, which remains required.
Zero-gain triggers do not advance rotation. Panic resets rotation; ordinary note
and mixer edits retain it when the instrument resources are unchanged. Old pads
without variants keep their original behavior. Replacing a base sample clears
its variants; clearing variants alone preserves the base sample.

### Note-length pads (`gate`)

A pad plays its whole sample by default (a one-shot). Add `"gate": true` and
the pad follows the note: when the note ends the sample fades out over about
30 ms. One long sample then covers every length — a sustained 808, a pad, a
vocal chop — instead of a pre-rendered file per duration.

```json
{ "pitch": 36, "path": "samples/808-long.wav", "gate": true }
```

Length comes from the note's `duration` in a piano-roll pattern, or from the
pattern's `gate` fraction of a 16th in a step pattern. Overlapping repeats of
the same pitch each keep their own length. Live playback and export behave the
same. Create pads with MCP `set_sampler_pad(track_id, pitch, path, gain?, gate?)`
(a track without a sampler becomes one), or toggle Gate per pad in the GUI FX tab.

All sample loading occurs when preparing strips, outside the audio callback.
Voices refer to the selected preloaded take, so another hit cannot change an
already sounding voice. Each strip reserves 128 sampler voices; overload steals
the oldest voice and increments `audio_diagnostics.sampler_voice_steals`.
This is a bounded overload policy, not seamless unlimited polyphony.

Live playback and export share selection. Range renders warm from song start to
preserve rotation history. Missing takes fail export with an explicit error;
asset resolution and render provenance include every alternate take.

Use MCP `set_sampler_variants(track_id, pitch, variants)` to edit a pad through
the validated project/session path. `[]` clears its takes. In the GUI FX tab,
Base replaces the sample; +Soft/+Hard append takes to ranges 1–63 and 64–127.
All changes use undo. Shift+click a step or piano-roll note to increase velocity,
Alt+click to decrease it; step cells show velocity and piano-roll starts show
velocity in their hover help. These controls preserve an existing note's onset
and duration. Step velocity 1 retains its legacy meaning (row-default); explicit
step dynamics use 2–127.

## LFO modulators

Each track's `modulators` list adds movement over time:

```json
"modulators": [
  { "dest": "cutoff", "shape": "sine", "rate_hz": 0.25, "depth": 0.3, "phase": 0.0 }
]
```

`dest` is `cutoff`, `volume`, `pan` or `resonance`; `shape` is `sine`,
`triangle`, `saw` or `square`; `rate_hz` is 0–100; `depth` (0–1) is the swing
either side of the track's own value; `phase` (0–1) offsets the start.

| dest | What moves | Track types |
|------|-----------|-------------|
| `cutoff` | The track's insert low-pass, around `effects.cutoff` (same curve) | all |
| `volume` | Sampler, audio and CLAP tracks: the fader, around `volume` (tops out at 1.0). SoundFont tracks: the synth's MIDI volume (CC7), on top of the fader | all |
| `pan` | The pan position, around `pan` | all |
| `resonance` | Sent to SoundFont synths as CC71; the built-in filter is one-pole, so there is no audible resonance | SoundFont |

The mixer glides between LFO values (and between fader, pan and mute edits),
so sweeps and live changes do not step or click. Removing a modulator returns
the track to its saved value. Use MCP `set_modulators(track_id, modulators)`.

## Per-track recording input

Tracks may include an optional `input` object. Omitting it inherits the user's
recording default device/channel and uses `auto` recording mode. This keeps older
project files compatible. The route affects recording on Audio tracks.

```json
"input": {
  "device": "Guitar interface",
  "channels": { "mono": 0 },
  "source": "guitar"
}
```

`device: null` selects the system default input. Channel indices are zero-based;
`{"stereo": [0, 1]}` records a stereo pair. `source` is `dry` (unprocessed),
`guitar` (print the current amp/cabinet into the WAV), or `auto` (the default:
print the rack when guitar monitoring is active on the same mono input). Device/channel changes
require finishing the current take. Unavailable named devices or channels
produce an error instead of silently recording another input.

## Volume automation, clip gain & MIDI CC expression

- **Track `volume_automation`**: optional sorted array of `{ "tick": u32, "gain": f32 }`
  breakpoints in arrangement ticks (480/bar, `gain` `0.0..=2.0`). Gain eases between
  points without overshooting them, and holds its final value after the last
  point. Gain multiplies the mixer
  level during live playback and offline export. In the desktop arrangement,
  turn on **Volume automation**, click to add a point, drag to move it, and
  right-click to remove it. Agents can edit the same points via
  `set_volume_automation`. To crossfade two tracks, draw a fade out on one
  and a fade in across the same bars on the other.
- **Arrangement slot `gain`**: optional per-clip gain multiplier (`0.0..=2.0`, default
  `1.0`) for spotlighting sections without duplicating patterns or tracks.
- **Piano-roll `cc_events` & expressive legato**: optional `cc_events` array of
  `{ "tick": u32, "cc": u8, "value": u8 }` (`cc` in `{1, 11, 64, 74}`) inside a
  piano-roll pattern, plus `legato_overlap_ticks` (`0..=240`) and optional
  `legato_max_gap_ticks` (rest threshold beyond which legato does not bridge notes).

