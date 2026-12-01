#!/usr/bin/env python3
"""Example 2: Harbor Glass — Arranging Around an Imported Audio Track (Before -> After).

1. Synthesizes a fresh, publish-safe solo acoustic nylon-guitar audio seed
   (`samples/seed-acoustic-motif.wav`, ~62s, 6/8 in E minor with natural rubato
   tempo drift) and encodes `before-seed.mp3`.
2. Imports that opaque WAV as an `audio_clip` in `harbor-glass.daw.json`,
   tempo-maps the 6/8 grid to its rubato phrasing, and arranges contrabass,
   brushed percussion, cello, flute counter-melodies, and harp around it.
3. Renders `after-arranged.mp3` and runs `daw-mcp` verification.
"""

from __future__ import annotations

import json
import random
import shutil
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "showcase" / "_tools"))

from mcp_helper import McpClient, encode_mp3, ffprobe_duration, render_wav, verify_project  # noqa: E402

HERE = Path(__file__).resolve().parent
SAMPLES_DIR = HERE / "samples"
SEED_WAV = SAMPLES_DIR / "seed-acoustic-motif.wav"
PROJECT_PATH = HERE / "harbor-glass.daw.json"
BEFORE_MP3 = HERE / "before-seed.mp3"
AFTER_MP3 = HERE / "after-arranged.mp3"
ANALYSIS_PATH = HERE / "analysis.json"

BAR = 360  # 6/8: 6 eighth notes * 60 ticks = 360 ticks/bar
EIGHTH = 60
TOTAL_BARS = 32
BASE_BPM = 92.0  # quarter-note BPM; 6/8 bar = 3 quarters (~1.95s/bar -> 32 bars ~63s)

# Natural rubato tempo curve shared between the recorded guitar seed & the band
TEMPO_CHANGES = [
    {"tick": 0, "bpm": 92.0},
    {"tick": 8 * BAR, "bpm": 94.5, "ramp": True},
    {"tick": 16 * BAR, "bpm": 90.5, "ramp": True},
    {"tick": 24 * BAR, "bpm": 93.5, "ramp": True},
    {"tick": 28 * BAR, "bpm": 85.0, "ramp": True},
]

rng = random.Random(20261202)


def n(pitch: int, tick: int, dur: int, vel: int) -> dict:
    return {
        "pitch": max(24, min(108, int(pitch))),
        "tick": max(0, int(tick)),
        "duration": max(15, int(dur)),
        "vel": max(18, min(127, int(vel))),
    }


def jv(base: int, spread: int = 5) -> int:
    return max(20, min(127, base + rng.randint(-spread, spread)))


def fx(**kwargs) -> dict:
    base = {
        "reverb": 0.16, "chorus": 0.0, "cutoff": 1.0, "resonance": 0.0,
        "lfo_depth": 0.0, "send_delay": 0.0, "delay_time_ms": 0,
        "delay_feedback": 0.35, "delay_mix": 0.0, "drive": 0.0,
        "eq_low_gain": 0.0, "eq_mid_gain": 0.0, "eq_high_gain": 0.0, "eq_mid_freq": 1500.0,
        "comp_threshold": 0.0, "comp_ratio": 1.0, "comp_attack_ms": 10.0, "comp_release_ms": 100.0,
    }
    base.update(kwargs)
    return base


# 8-bar E minor harmonic cycle (repeated 4 times across 32 bars):
# Em9 | Cmaj7 | G/B | D6/F# | Am9 | Em/G | F#m7b5 | B7sus4 -> B7
PROGRESSION_8 = [
    # (bass_root, guitar_arp_6, cello_voicing)
    (40, [40, 52, 55, 59, 62, 59], [40, 55, 59]),   # Em9
    (36, [36, 48, 55, 59, 64, 59], [36, 55, 59]),   # Cmaj7
    (35, [35, 47, 55, 59, 62, 59], [43, 55, 62]),   # G/B
    (30, [42, 50, 57, 62, 66, 62], [42, 54, 62]),   # D/F#
    (33, [33, 45, 52, 57, 60, 57], [45, 57, 60]),   # Am9
    (40, [43, 52, 55, 59, 64, 59], [43, 55, 64]),   # Em/G
    (30, [42, 48, 52, 57, 60, 57], [42, 52, 60]),   # F#m7b5
    (35, [35, 47, 54, 57, 63, 57], [47, 54, 63]),   # B7
]


def generate_seed_guitar_wav() -> float:
    """Create a standalone solo nylon-guitar recording WAV with rubato feel."""
    SAMPLES_DIR.mkdir(parents=True, exist_ok=True)
    notes = []
    ccs = []
    # Top lyrical melody woven over 6/8 fingerpicking
    melody_by_bar = {
        2: [(180, 67, 165, 86)],
        3: [(0, 66, 170, 82), (240, 64, 110, 76)],
        6: [(180, 69, 170, 88)],
        7: [(0, 67, 160, 84), (180, 66, 175, 80)],
        10: [(0, 71, 170, 90), (180, 72, 110, 86), (300, 71, 55, 78)],
        11: [(0, 69, 280, 88)],
        14: [(180, 67, 110, 84), (300, 69, 55, 80)],
        15: [(0, 66, 300, 84)],
        18: [(0, 74, 160, 92), (180, 72, 110, 86), (300, 71, 55, 82)],
        19: [(0, 69, 175, 86), (180, 67, 170, 80)],
        22: [(0, 71, 170, 88), (180, 69, 170, 84)],
        23: [(0, 66, 310, 82)],
        26: [(0, 67, 165, 82), (180, 66, 165, 78)],
        27: [(0, 64, 290, 80)],
        30: [(0, 66, 310, 74)],
    }

    for b in range(TOTAL_BARS):
        off = b * BAR
        _, arp, _ = PROGRESSION_8[b % 8]
        if b == 31:
            # Final natural rolled Em9 harmonic chord
            for i, p in enumerate([40, 52, 55, 59, 62, 67]):
                notes.append(n(p, off + i * 10, 340, 74 - i * 2))
            ccs.append({"tick": off, "cc": 64, "value": 115})
            ccs.append({"tick": off + 350, "cc": 64, "value": 0})
            continue
        for step_idx, p in enumerate(arp):
            # Subtle human fingerpicking micro-timing
            micro = rng.randint(-4, 5) if step_idx > 0 else 0
            vel = 78 if step_idx == 0 else (68 if step_idx == 3 else 58)
            dur = 210 if step_idx in (0, 3) else 155
            notes.append(n(p, off + step_idx * EIGHTH + micro, dur, jv(vel, 5)))
        if b in melody_by_bar:
            for mt, mp, md, mv in melody_by_bar[b]:
                notes.append(n(mp, off + mt + rng.randint(-3, 4), md, jv(mv, 4)))
        ccs.append({"tick": off, "cc": 64, "value": 100})
        ccs.append({"tick": off + 335, "cc": 64, "value": 0})

    seed_proj = {
        "version": "0.1",
        "project": {
            "name": "Seed Acoustic Motif",
            "bpm": BASE_BPM,
            "time_signature": [6, 8],
            "key": "E",
            "scale": "minor",
            "swing": 0.0,
            "metronome": False,
            "humanize": 0.12,
            "timing": 0.07,
        },
        "tracks": [
            {
                "id": "nylon",
                "name": "Solo Nylon Guitar",
                "type": "melodic",
                "instrument": {"type": "soundfont", "preset": 24, "bank": 0},
                "volume": 0.92,
                "pan": 0.0,
                "muted": False,
                "patterns": ["p_seed"],
                "effects": fx(reverb=0.22, eq_low_gain=-1.5, eq_mid_gain=1.0, eq_mid_freq=1800.0, eq_high_gain=-1.5),
                "modulators": [],
            }
        ],
        "patterns": [
            {
                "type": "piano_roll",
                "id": "p_seed",
                "name": "Solo Guitar Seed",
                "bars": TOTAL_BARS,
                "ticks_per_bar": BAR,
                "notes": sorted(notes, key=lambda x: (x["tick"], x["pitch"])),
                "legato": False,
                "swing": 0.0,
                "pitch_bends": [],
                "cc_events": ccs,
            }
        ],
        "arrangement": [
            {"track": "nylon", "pattern": "p_seed", "bar": 0, "len_bars": TOTAL_BARS}
        ],
        "returns": {
            "reverb": {"gain": 0.85, "room_size": 0.42, "damping": 0.58, "width": 0.75, "low_cut_hz": 160.0, "high_cut_hz": 7500.0},
            "delay": {"gain": 0.0, "time_ms": 300, "feedback": 0.2},
        },
        "tempo_changes": TEMPO_CHANGES,
    }

    tmp_proj = HERE / "_seed_tmp.daw.json"
    try:
        tmp_proj.write_text(json.dumps(seed_proj, indent=2))
        render_wav(tmp_proj, SEED_WAV)
    finally:
        if tmp_proj.exists():
            tmp_proj.unlink()

    dur = encode_mp3(SEED_WAV, BEFORE_MP3)
    return dur


def build_arrangement_project(seed_len_sec: float) -> dict:
    # 1. Contrabass pizz (bars 4..27)
    bass_notes = []
    for b in range(4, 28):
        off = (b - 4) * BAR
        root, _, _ = PROGRESSION_8[b % 8]
        # 6/8 dotted-quarter pulse with melodic approach
        bass_notes.append(n(root, off + 0, 170, jv(92, 5)))
        if b % 2 == 1:
            bass_notes.append(n(root + 7, off + 180, 110, jv(78, 5)))
            bass_notes.append(n(root + 5, off + 300, 55, jv(68, 4)))
        else:
            bass_notes.append(n(root + 7, off + 180, 160, jv(80, 5)))

    # 2. Gentle 6/8 percussion (bars 8..27)
    drum_notes = []
    for b in range(8, 28):
        off = (b - 8) * BAR
        # Soft kick on 1, warm cross-stick (37) on 4 (tick 180)
        drum_notes.append(n(36, off + 0, 70, jv(70, 5)))
        if b >= 16:
            drum_notes.append(n(36, off + 120, 50, jv(42, 4)))
        drum_notes.append(n(37, off + 180, 50, jv(68, 5)))
        # Delicate 6/8 ride/hat sway
        for step, v in [(0, 48), (60, 32), (120, 42), (180, 52), (240, 34), (300, 44)]:
            drum_notes.append(n(51 if b >= 16 else 42, off + step, 60, jv(v, 4)))
        if b in (15, 23):
            drum_notes.append(n(45, off + 300, 55, 62))

    # 3. Cello ensemble swells (bars 12..27)
    cello_notes = []
    cello_cc = []
    for b in range(12, 28):
        off = (b - 12) * BAR
        _, _, voicing = PROGRESSION_8[b % 8]
        for p in voicing:
            cello_notes.append(n(p, off, 340, jv(74 if b < 16 else 84, 4)))
        cello_cc.append({"tick": off, "cc": 11, "value": 72})
        cello_cc.append({"tick": off + 180, "cc": 11, "value": 106})
        cello_cc.append({"tick": off + 330, "cc": 11, "value": 78})

    # 4. Expressive Flute counter-melody (bars 16..27, filling rests around guitar)
    # Recurring 4-note cell: E5(76)->D5(74)->B4(71)->D5(74) with >=360-tick breath rests between phrases
    flute_phrases = [
        # Phrase 1 (bars 16-18, then breath on bar 19)
        (0, 60, 76, 105, 92), (0, 180, 74, 105, 94), (0, 300, 71, 55, 88),
        (1, 0, 74, 180, 96),
        (2, 60, 76, 105, 92), (2, 180, 78, 170, 98),
        # Bar 3 empty for breath!
        # Phrase 2 (bars 20-22, then breath on bar 23)
        (4, 60, 79, 105, 100), (4, 180, 76, 105, 96), (4, 300, 74, 55, 90),
        (5, 0, 76, 190, 98),
        (6, 60, 74, 105, 92), (6, 180, 71, 170, 88),
        # Bar 7 empty for breath!
        # Phrase 3 (bars 24-27)
        (8, 60, 76, 105, 94), (8, 180, 74, 105, 96), (8, 300, 71, 55, 90),
        (9, 0, 74, 180, 98),
        (10, 60, 76, 105, 92), (10, 180, 74, 105, 88),
        (11, 0, 71, 240, 86),
    ]
    flute_notes = [n(p, b * BAR + t, d, jv(v, 4)) for b, t, p, d, v in flute_phrases]
    flute_cc = [
        {"tick": 0, "cc": 11, "value": 85},
        {"tick": 4 * BAR + 180, "cc": 11, "value": 112},
        {"tick": 11 * BAR, "cc": 11, "value": 80},
    ]

    # 5. Shimmering Harp highlights (bars 20..27)
    harp_notes = []
    for b in range(20, 28):
        off = (b - 20) * BAR
        _, arp, _ = PROGRESSION_8[b % 8]
        # High octave 6/8 sparkles on beats 1, 3, 5
        for idx, step in enumerate([0, 120, 240]):
            harp_notes.append(n(arp[(idx + 2) % len(arp)] + 12, off + step, 180, jv(66, 5)))

    patterns = [
        {"type": "piano_roll", "id": "p_bass", "name": "Contrabass 6/8", "bars": 24, "ticks_per_bar": BAR, "notes": bass_notes, "legato": False, "swing": 0.0, "pitch_bends": [], "cc_events": []},
        {"type": "piano_roll", "id": "p_drums", "name": "Brushed 6/8 Sway", "bars": 20, "ticks_per_bar": BAR, "notes": drum_notes, "legato": False, "swing": 0.0, "pitch_bends": [], "cc_events": []},
        {"type": "piano_roll", "id": "p_cello", "name": "Cello Swells", "bars": 16, "ticks_per_bar": BAR, "notes": cello_notes, "legato": True, "swing": 0.0, "pitch_bends": [], "cc_events": cello_cc},
        {"type": "piano_roll", "id": "p_flute", "name": "Flute Counter-Melody", "bars": 12, "ticks_per_bar": BAR, "notes": flute_notes, "legato": False, "swing": 0.0, "pitch_bends": [], "cc_events": flute_cc},
        {"type": "piano_roll", "id": "p_harp", "name": "Harp Highlights", "bars": 8, "ticks_per_bar": BAR, "notes": harp_notes, "legato": False, "swing": 0.0, "pitch_bends": [], "cc_events": []},
    ]

    tracks = [
        {
            "id": "seed_guitar",
            "name": "Imported Acoustic Guitar (Seed)",
            "type": "audio",
            "instrument": {"type": "audio_file", "path": ""},
            "volume": 0.56,
            "pan": -0.10,
            "muted": False,
            "patterns": [],
            "effects": fx(reverb=0.18, eq_low_gain=-2.0, eq_high_gain=-1.0, comp_threshold=-18.0, comp_ratio=2.4),
            "modulators": [],
        },
        {
            "id": "contrabass",
            "name": "Contrabass Pizz",
            "type": "melodic",
            "instrument": {"type": "sfz", "path": "../../assets/sfz/meatbass/Caravan_Meatbass.sfz"},
            "volume": 0.68,
            "pan": 0.0,
            "muted": False,
            "patterns": ["p_bass"],
            "effects": fx(reverb=0.04, eq_low_gain=1.0, eq_mid_gain=-2.0, eq_mid_freq=320.0, eq_high_gain=-3.0, comp_threshold=-18.0, comp_ratio=2.5),
            "modulators": [],
        },
        {
            "id": "percussion",
            "name": "Brushed Percussion",
            "type": "drum",
            "instrument": {"type": "sfz", "path": "../../assets/sfz/avl-drumkits/Black_Pearl_5pc.sfz"},
            "volume": 0.82,
            "pan": 0.08,
            "muted": False,
            "patterns": ["p_drums"],
            "effects": fx(reverb=0.18, eq_low_gain=-1.5, eq_high_gain=-0.5),
            "modulators": [],
        },
        {
            "id": "cello",
            "name": "Cello Ensemble",
            "type": "melodic",
            "instrument": {"type": "soundfont", "preset": 42, "bank": 0, "soundfont": "../../assets/MuseScore_General.sf2"},
            "volume": 1.32,
            "pan": 0.36,
            "muted": False,
            "patterns": ["p_cello"],
            "effects": fx(reverb=0.28, eq_low_gain=-3.0, eq_mid_gain=-1.0, eq_mid_freq=700.0),
            "modulators": [],
            "volume_automation": [
                {"tick": 12 * BAR, "gain": 1.30},
                {"tick": 16 * BAR, "gain": 1.12},
                {"tick": 24 * BAR, "gain": 1.24},
                {"tick": 28 * BAR, "gain": 0.55},
            ],
        },
        {
            "id": "flute",
            "name": "Flute Counter-Melody",
            "type": "melodic",
            "instrument": {"type": "soundfont", "preset": 73, "bank": 0, "soundfont": "../../assets/MuseScore_General.sf2"},
            "volume": 1.24,
            "pan": 0.24,
            "muted": False,
            "patterns": ["p_flute"],
            "effects": fx(reverb=0.28, send_delay=0.16, eq_low_gain=-6.0, eq_mid_gain=1.0, eq_mid_freq=2400.0),
            "modulators": [],
        },
        {
            "id": "harp",
            "name": "Harp Sparkles",
            "type": "melodic",
            "instrument": {"type": "soundfont", "preset": 46, "bank": 0, "soundfont": "../../assets/MuseScore_General.sf2"},
            "volume": 1.32,
            "pan": -0.38,
            "muted": False,
            "patterns": ["p_harp"],
            "effects": fx(reverb=0.30, send_delay=0.18, eq_low_gain=-5.0),
            "modulators": [],
        },
    ]

    arrangement = [
        {"track": "contrabass", "pattern": "p_bass", "bar": 4, "len_bars": 24},
        {"track": "percussion", "pattern": "p_drums", "bar": 8, "len_bars": 20},
        {"track": "cello", "pattern": "p_cello", "bar": 12, "len_bars": 16},
        {"track": "flute", "pattern": "p_flute", "bar": 16, "len_bars": 12},
        {"track": "harp", "pattern": "p_harp", "bar": 20, "len_bars": 8},
    ]

    return {
        "version": "0.1",
        "project": {
            "name": "Harbor Glass",
            "bpm": BASE_BPM,
            "time_signature": [6, 8],
            "key": "E",
            "scale": "minor",
            "swing": 0.0,
            "metronome": False,
            "humanize": 0.10,
            "timing": 0.05,
        },
        "tracks": tracks,
        "patterns": patterns,
        "arrangement": arrangement,
        "audio_clips": [
            {
                "track": "seed_guitar",
                "path": "samples/seed-acoustic-motif.wav",
                "start_sec": 0.0,
                "offset_sec": 0.0,
                "len_sec": round(seed_len_sec, 4),
                "gain": 1.0,
            }
        ],
        "returns": {
            "reverb": {"gain": 0.90, "room_size": 0.56, "damping": 0.50, "width": 0.95, "low_cut_hz": 180.0, "high_cut_hz": 8500.0},
            "delay": {"gain": 0.55, "time_ms": 325, "feedback": 0.24, "sync": "eighth_dotted", "mode": "ping_pong"},
        },
        "tempo_changes": TEMPO_CHANGES,
    }


def main() -> None:
    before_dur = generate_seed_guitar_wav()
    seed_dur = ffprobe_duration(SEED_WAV)
    proj = build_arrangement_project(seed_dur)
    PROJECT_PATH.write_text(json.dumps(proj, indent=2) + "\n")

    tmp_wav = HERE / "after-arranged.tmp.wav"
    try:
        render_wav(PROJECT_PATH, tmp_wav)
        after_dur = encode_mp3(tmp_wav, AFTER_MP3)
    finally:
        if tmp_wav.exists():
            tmp_wav.unlink()

    report = verify_project(PROJECT_PATH, lead_track_id="seed_guitar", check_tracks_span=(0, 32))
    # Also analyze melodic contour of the flute counter-melody and full-band LAR (bars 12..28)
    with McpClient(PROJECT_PATH) as mcp:
        report["raw"]["analyze_melody_flute"] = mcp.call("analyze_melody", {"track_id": "flute"})
        report["raw"]["analyze_mix_band"] = mcp.call("analyze_mix", {"lead_track_id": "seed_guitar", "start_bar": 12, "end_bar": 28})
    report["before_duration_sec"] = before_dur
    report["after_duration_sec"] = after_dur
    ANALYSIS_PATH.write_text(json.dumps(report, indent=2) + "\n")
    renders_dir = HERE / "renders"
    if renders_dir.exists():
        shutil.rmtree(renders_dir)
    print(f"Before duration: {before_dur}s | After duration: {after_dur}s")
    print("Metrics:", json.dumps(report["metrics"], indent=2))
    print("\n--- LISTEN ---\n" + report["raw"]["listen"])
    print("\n--- ANALYZE_MIX ---\n" + report["raw"]["analyze_mix"])
    print("\n--- ANALYZE_ARRANGEMENT ---\n" + report["raw"]["analyze_arrangement"])
    print("\n--- ANALYZE_MELODY_FLUTE ---\n" + report["raw"].get("analyze_melody_flute", ""))


if __name__ == "__main__":
    main()
