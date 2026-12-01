#!/usr/bin/env python3
"""Example 5: Glass Meridian (Mix Rescue) — Surgical Revision (Before -> After).

5/4 atmospheric chamber/post-rock (108 BPM, A minor, 22 bars = ~61.1s).
Demonstrates daw-ai's signature workflow: taking a muddy, flat, poorly balanced
rough sketch (`before-rough.daw.json`) and rescuing it purely through
surgical arrangement staggering, EQ carving, stereo placement, CLAP reverb,
and volume automation (`after-rescued.daw.json`) — then capturing the real
`daw-mcp` `diff_project` changelog and Music-CI `snapshot`/`check` verification.
"""

from __future__ import annotations

import json
import random
import shutil
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "showcase" / "_tools"))

from mcp_helper import McpClient, render_mp3, verify_project  # noqa: E402

HERE = Path(__file__).resolve().parent
BEFORE_PROJ = HERE / "before-rough.daw.json"
AFTER_PROJ = HERE / "after-rescued.daw.json"
BEFORE_MP3 = HERE / "before-rough.mp3"
AFTER_MP3 = HERE / "after-rescued.mp3"
BEFORE_ANALYSIS = HERE / "analysis-before.json"
AFTER_ANALYSIS = HERE / "analysis-after.json"
DIFF_TXT = HERE / "diff.txt"

BAR = 600   # 5/4: 5 quarter notes * 120 ticks = 600 ticks/bar
BEAT = 120
TOTAL_BARS = 22
BPM = 108.0

rng = random.Random(20261205)


def n(pitch: int, tick: int, dur: int, vel: int, micro: int = 0) -> dict:
    return {
        "pitch": max(24, min(108, int(pitch))),
        "tick": max(0, int(tick) + int(micro)),
        "duration": max(15, int(dur)),
        "vel": max(20, min(127, int(vel))),
    }


def jv(base: int, spread: int = 4) -> int:
    return max(22, min(127, base + rng.randint(-spread, spread)))


def fx(**kwargs) -> dict:
    base = {
        "reverb": 0.14, "chorus": 0.0, "cutoff": 1.0, "resonance": 0.0,
        "lfo_depth": 0.0, "send_delay": 0.0, "delay_time_ms": 0,
        "delay_feedback": 0.35, "delay_mix": 0.0, "drive": 0.0,
        "eq_low_gain": 0.0, "eq_mid_gain": 0.0, "eq_high_gain": 0.0, "eq_mid_freq": 1500.0,
        "comp_threshold": 0.0, "comp_ratio": 1.0, "comp_attack_ms": 10.0, "comp_release_ms": 100.0,
    }
    base.update(kwargs)
    return base


# 4-bar A minor 5/4 progression: Am9 | Fmaj7 | Dm9 | Em7
CHORDS_4 = [
    # (bass_root, harp_arp_5, cello_voicing)
    (33, [45, 52, 57, 60, 64, 57, 60, 64, 67, 64], [45, 52, 60]),   # Am9
    (29, [41, 48, 53, 57, 60, 53, 57, 60, 64, 60], [41, 48, 57]),   # Fmaj7
    (38, [38, 45, 50, 53, 57, 50, 53, 57, 60, 57], [38, 50, 57]),   # Dm9
    (40, [40, 47, 52, 55, 59, 52, 55, 59, 62, 59], [40, 47, 55]),   # Em7
]


def build_shared_patterns() -> dict[str, list[dict]]:
    """Compose the musical material shared across Before and After."""
    # Harp 3+2 5/4 eighth-note arpeggios (bars 0..21)
    harp_full = []
    for b in range(TOTAL_BARS):
        off = b * BAR
        _, arp, _ = CHORDS_4[b % 4]
        if b == 21:
            for i, p in enumerate([45, 52, 57, 60, 64, 72]):
                harp_full.append(n(p, off + i * 12, 520, 74 - i * 2))
            continue
        for idx, p in enumerate(arp):
            acc = 84 if idx in (0, 6) else 66
            harp_full.append(n(p, off + idx * 60, 140, jv(acc, 4), micro=rng.randint(-2, 3)))

    # Upright bass 3+2 grounded 5/4 pulse
    bass_full = []
    for b in range(TOTAL_BARS):
        off = b * BAR
        root, _, _ = CHORDS_4[b % 4]
        if b == 21:
            bass_full.append(n(33, off, 480, 78))
            continue
        bass_full.append(n(root, off + 0, 260, jv(92, 4)))
        bass_full.append(n(root + 7, off + 360, 200, jv(80, 4)))

    # Cello sustained harmonic bed
    cello_full = []
    for b in range(TOTAL_BARS):
        off = b * BAR
        _, _, voicing = CHORDS_4[b % 4]
        if b == 21:
            cello_full.append(n(45, off, 500, 68))
            continue
        for p in voicing:
            cello_full.append(n(p, off, BAR - 20, jv(78, 4)))

    # 5/4 drums (3+2 groove: kick on 1 & 4, sidestick/snare on 3 & 5, ride 8ths)
    drums_full = []
    for b in range(TOTAL_BARS):
        off = b * BAR
        if b >= 20:
            continue
        drums_full.append(n(36, off + 0, 80, jv(96, 5)))
        drums_full.append(n(36, off + 360, 70, jv(86, 5)))
        drums_full.append(n(38 if b >= 12 else 37, off + 240, 60, jv(84, 5)))
        drums_full.append(n(38 if b >= 12 else 37, off + 480, 60, jv(78, 5)))
        for step in range(0, 600, 60):
            acc = 66 if step in (0, 240, 360) else 44
            drums_full.append(n(51, off + step, 60, jv(acc, 5), micro=rng.randint(-2, 3)))
        if b in (11, 15, 17):
            drums_full.append(n(49, off, 180, 88))

    # Expressive 5/4 Flute Lead theme (A4->C5->E5->D5 motif with rests & peaks)
    flute_full = []
    # Phrase structure across 22 bars (active bars 4..20 in rescued, 0..21 in rough)
    theme_4bar = [
        # Bar 0 of phrase: motif A: A4(69) -> C5(72) -> E5(76) -> D5(74)
        [(60, 69, 105, 88), (180, 72, 105, 94), (300, 76, 165, 104), (480, 74, 105, 96)],
        # Bar 1: C5(72) -> B4(71) -> A4(69) + breath rest
        [(0, 72, 110, 96), (120, 71, 110, 92), (240, 69, 220, 94)],
        # Bar 2: upward answer: D5(74) -> F5(77) -> E5(76) -> C5(72)
        [(60, 74, 105, 94), (180, 77, 105, 102), (300, 76, 165, 106), (480, 72, 105, 96)],
        # Bar 3: B4(71) -> E4(64)/A4(69) + breath rest
        [(0, 71, 170, 94), (240, 69, 200, 88)],
    ]
    for b in range(TOTAL_BARS):
        if b in (2, 3, 18, 21):
            # Natural phrasing rests in rough & rescued
            if b == 21:
                flute_full.append(n(69, b * BAR, 460, 82))
            continue
        off = b * BAR
        lift = 12 if 12 <= b <= 17 else 0
        for t, p, d, v in theme_4bar[b % 4]:
            flute_full.append(n(p + lift, off + t, d, jv(v + (6 if lift else 0), 4), micro=rng.randint(-3, 3)))

    def subset(notes_list: list[dict], start_bar: int, end_bar: int) -> list[dict]:
        s_tick = start_bar * BAR
        e_tick = end_bar * BAR
        out = []
        for x in notes_list:
            if s_tick <= x["tick"] < e_tick:
                y = dict(x)
                y["tick"] -= s_tick
                out.append(y)
        return out

    return {
        "harp_full": harp_full,
        "bass_full": bass_full,
        "cello_full": cello_full,
        "drums_full": drums_full,
        "flute_full": flute_full,
        "subset": subset,  # helper
    }


def build_before_rough(mat: dict) -> dict:
    """Rough unmixed, flat, center-mono sketch with low-mid mud & buried lead."""
    patterns = [
        {"type": "piano_roll", "id": "p_harp", "name": "Harp Arp", "bars": TOTAL_BARS, "ticks_per_bar": BAR, "notes": mat["harp_full"], "legato": False, "swing": 0.0, "pitch_bends": [], "cc_events": []},
        {"type": "piano_roll", "id": "p_bass", "name": "Upright Bass", "bars": TOTAL_BARS, "ticks_per_bar": BAR, "notes": mat["bass_full"], "legato": False, "swing": 0.0, "pitch_bends": [], "cc_events": []},
        {"type": "piano_roll", "id": "p_cello", "name": "Cello Bed", "bars": TOTAL_BARS, "ticks_per_bar": BAR, "notes": mat["cello_full"], "legato": True, "swing": 0.0, "pitch_bends": [], "cc_events": []},
        {"type": "piano_roll", "id": "p_drums", "name": "5/4 Drums", "bars": TOTAL_BARS, "ticks_per_bar": BAR, "notes": mat["drums_full"], "legato": False, "swing": 0.0, "pitch_bends": [], "cc_events": []},
        {"type": "piano_roll", "id": "p_flute", "name": "Flute Lead", "bars": TOTAL_BARS, "ticks_per_bar": BAR, "notes": mat["flute_full"], "legato": False, "swing": 0.0, "pitch_bends": [], "cc_events": []},
    ]
    tracks = [
        {
            "id": "flute_lead", "name": "Flute Lead", "type": "melodic",
            "instrument": {"type": "soundfont", "preset": 73, "bank": 0, "soundfont": "../../assets/MuseScore_General.sf2"},
            "volume": 0.30, "pan": 0.0, "muted": False, "patterns": ["p_flute"],
            "effects": fx(reverb=0.05, eq_low_gain=2.0, eq_high_gain=-3.0),
            "modulators": [],
        },
        {
            "id": "cello_bed", "name": "Cello Bed", "type": "melodic",
            "instrument": {"type": "soundfont", "preset": 42, "bank": 0, "soundfont": "../../assets/MuseScore_General.sf2"},
            "volume": 1.35, "pan": 0.0, "muted": False, "patterns": ["p_cello"],
            "effects": fx(reverb=0.10, eq_low_gain=4.5, eq_mid_gain=3.0, eq_mid_freq=500.0),
            "modulators": [],
        },
        {
            "id": "harp_arp", "name": "Harp Arp", "type": "melodic",
            "instrument": {"type": "soundfont", "preset": 46, "bank": 0, "soundfont": "../../assets/MuseScore_General.sf2"},
            "volume": 1.25, "pan": 0.0, "muted": False, "patterns": ["p_harp"],
            "effects": fx(reverb=0.10, eq_low_gain=4.0, eq_mid_gain=2.5, eq_mid_freq=800.0),
            "modulators": [],
        },
        {
            "id": "upright_bass", "name": "Upright Bass", "type": "melodic",
            "instrument": {"type": "sfz", "path": "../../assets/sfz/meatbass/Caravan_Meatbass.sfz"},
            "volume": 0.96, "pan": 0.0, "muted": False, "patterns": ["p_bass"],
            "effects": fx(reverb=0.45, eq_low_gain=3.5),
            "modulators": [],
        },
        {
            "id": "drums", "name": "5/4 Drums", "type": "drum",
            "instrument": {"type": "sfz", "path": "../../assets/sfz/avl-drumkits/Black_Pearl_5pc.sfz"},
            "volume": 0.56, "pan": 0.0, "muted": False, "patterns": ["p_drums"],
            "effects": fx(reverb=0.08),
            "modulators": [],
        },
    ]
    arrangement = [
        {"track": "flute_lead", "pattern": "p_flute", "bar": 0, "len_bars": TOTAL_BARS},
        {"track": "cello_bed", "pattern": "p_cello", "bar": 0, "len_bars": TOTAL_BARS},
        {"track": "harp_arp", "pattern": "p_harp", "bar": 0, "len_bars": TOTAL_BARS},
        {"track": "upright_bass", "pattern": "p_bass", "bar": 0, "len_bars": TOTAL_BARS},
        {"track": "drums", "pattern": "p_drums", "bar": 0, "len_bars": TOTAL_BARS},
    ]
    return {
        "version": "0.1",
        "project": {"name": "Glass Meridian", "bpm": BPM, "time_signature": [5, 4], "key": "A", "scale": "minor", "swing": 0.0, "metronome": False, "humanize": 0.06, "timing": 0.03},
        "tracks": tracks,
        "patterns": patterns,
        "arrangement": arrangement,
        "returns": {"reverb": {"gain": 0.70, "room_size": 0.45, "damping": 0.45, "width": 0.4}, "delay": {"gain": 0.2, "time_ms": 300, "feedback": 0.2}},
    }


def build_after_rescued(mat: dict) -> dict:
    """Same composition rescued via staggered arc, EQ carving, panning, CLAP reverb, and automation."""
    sub = mat["subset"]
    patterns = [
        {"type": "piano_roll", "id": "p_harp", "name": "Harp Arp", "bars": TOTAL_BARS, "ticks_per_bar": BAR, "notes": mat["harp_full"], "legato": False, "swing": 0.0, "pitch_bends": [], "cc_events": []},
        {"type": "piano_roll", "id": "p_bass", "name": "Upright Bass (Bars 2-17)", "bars": 16, "ticks_per_bar": BAR, "notes": sub(mat["bass_full"], 2, 18), "legato": False, "swing": 0.0, "pitch_bends": [], "cc_events": []},
        {"type": "piano_roll", "id": "p_cello", "name": "Cello Bed (Bars 8-17)", "bars": 10, "ticks_per_bar": BAR, "notes": sub(mat["cello_full"], 8, 18), "legato": True, "swing": 0.0, "pitch_bends": [], "cc_events": []},
        {"type": "piano_roll", "id": "p_drums", "name": "5/4 Drums (Bars 8-17)", "bars": 10, "ticks_per_bar": BAR, "notes": sub(mat["drums_full"], 8, 18), "legato": False, "swing": 0.0, "pitch_bends": [], "cc_events": []},
        {"type": "piano_roll", "id": "p_flute", "name": "Flute Lead (Bars 4-21)", "bars": 18, "ticks_per_bar": BAR, "notes": sub(mat["flute_full"], 4, 22), "legato": False, "swing": 0.0, "pitch_bends": [], "cc_events": []},
    ]
    tracks = [
        {
            "id": "flute_lead", "name": "Flute Lead", "type": "melodic",
            "instrument": {"type": "soundfont", "preset": 73, "bank": 0, "soundfont": "../../assets/MuseScore_General.sf2"},
            "volume": 1.36, "pan": -0.06, "muted": False, "patterns": ["p_flute"],
            "effects": fx(reverb=0.28, send_delay=0.22, eq_low_gain=-6.0, eq_mid_gain=2.5, eq_mid_freq=2400.0, eq_high_gain=1.2, comp_threshold=-24.0, comp_ratio=3.2),
            "clap_fx": [
                {"uid": "c_flute_rev", "path": "~/.clap/RoomReverb.clap", "id": "com.elephantdsp.roomreverb", "params": {}}
            ],
            "modulators": [],
            "volume_automation": [
                {"tick": 4 * BAR, "gain": 1.24},
                {"tick": 12 * BAR, "gain": 1.46},
                {"tick": 18 * BAR, "gain": 1.04},
            ],
        },
        {
            "id": "cello_bed", "name": "Cello Bed", "type": "melodic",
            "instrument": {"type": "soundfont", "preset": 42, "bank": 0, "soundfont": "../../assets/MuseScore_General.sf2"},
            "volume": 0.86, "pan": 0.42, "muted": False, "patterns": ["p_cello"],
            "effects": fx(reverb=0.28, eq_low_gain=-3.0, eq_mid_gain=-2.0, eq_mid_freq=700.0),
            "modulators": [],
            "volume_automation": [
                {"tick": 8 * BAR, "gain": 0.82},
                {"tick": 12 * BAR, "gain": 0.90},
                {"tick": 16 * BAR, "gain": 0.72},
            ],
        },
        {
            "id": "harp_arp", "name": "Harp Arp", "type": "melodic",
            "instrument": {"type": "soundfont", "preset": 46, "bank": 0, "soundfont": "../../assets/MuseScore_General.sf2"},
            "volume": 0.98, "pan": -0.46, "muted": False, "patterns": ["p_harp"],
            "effects": fx(reverb=0.26, send_delay=0.18, eq_low_gain=-4.5, eq_mid_gain=-1.5, eq_mid_freq=1000.0),
            "modulators": [],
            "volume_automation": [
                {"tick": 0, "gain": 1.08},
                {"tick": 4 * BAR, "gain": 0.86},
                {"tick": 12 * BAR, "gain": 0.92},
                {"tick": 18 * BAR, "gain": 0.94},
            ],
        },
        {
            "id": "upright_bass", "name": "Upright Bass", "type": "melodic",
            "instrument": {"type": "sfz", "path": "../../assets/sfz/meatbass/Caravan_Meatbass.sfz"},
            "volume": 0.82, "pan": 0.0, "muted": False, "patterns": ["p_bass"],
            "effects": fx(reverb=0.0, eq_low_gain=1.0, eq_mid_gain=-2.5, eq_mid_freq=350.0, eq_high_gain=-4.0, comp_threshold=-18.0, comp_ratio=3.0),
            "modulators": [],
        },
        {
            "id": "drums", "name": "5/4 Drums", "type": "drum",
            "instrument": {"type": "sfz", "path": "../../assets/sfz/avl-drumkits/Black_Pearl_5pc.sfz"},
            "volume": 0.64, "pan": 0.10, "muted": False, "patterns": ["p_drums"],
            "effects": fx(reverb=0.16, eq_low_gain=-1.5, eq_high_gain=-1.0, comp_threshold=-16.0, comp_ratio=2.5),
            "modulators": [],
        },
    ]
    arrangement = [
        {"track": "harp_arp", "pattern": "p_harp", "bar": 0, "len_bars": TOTAL_BARS},
        {"track": "upright_bass", "pattern": "p_bass", "bar": 2, "len_bars": 16},
        {"track": "flute_lead", "pattern": "p_flute", "bar": 4, "len_bars": 18},
        {"track": "cello_bed", "pattern": "p_cello", "bar": 8, "len_bars": 10},
        {"track": "drums", "pattern": "p_drums", "bar": 8, "len_bars": 10},
    ]
    return {
        "version": "0.1",
        "project": {"name": "Glass Meridian (Rescued)", "bpm": BPM, "time_signature": [5, 4], "key": "A", "scale": "minor", "swing": 0.0, "metronome": False, "humanize": 0.08, "timing": 0.04},
        "tracks": tracks,
        "patterns": patterns,
        "arrangement": arrangement,
        "returns": {
            "reverb": {"gain": 0.90, "room_size": 0.58, "damping": 0.50, "width": 0.96, "low_cut_hz": 180.0, "high_cut_hz": 8500.0},
            "delay": {"gain": 0.55, "time_ms": 416, "feedback": 0.28, "sync": "eighth_dotted", "mode": "ping_pong", "low_cut_hz": 260.0, "high_cut_hz": 6500.0},
        },
    }


def main() -> None:
    mat = build_shared_patterns()
    BEFORE_PROJ.write_text(json.dumps(build_before_rough(mat), indent=2) + "\n")
    AFTER_PROJ.write_text(json.dumps(build_after_rescued(mat), indent=2) + "\n")

    dur_before = render_mp3(BEFORE_PROJ, BEFORE_MP3)
    dur_after = render_mp3(AFTER_PROJ, AFTER_MP3)

    rep_before = verify_project(BEFORE_PROJ, lead_track_id="flute_lead", check_tracks_span=(0, 22))
    rep_before["duration_sec"] = dur_before
    BEFORE_ANALYSIS.write_text(json.dumps(rep_before, indent=2) + "\n")

    rep_after = verify_project(AFTER_PROJ, lead_track_id="flute_lead", check_tracks_span=(0, 22))
    rep_after["duration_sec"] = dur_after

    with McpClient(AFTER_PROJ) as mcp:
        diff_out = mcp.call("diff_project", {"other_path": str(BEFORE_PROJ)})
        snap_out = mcp.call("snapshot", {})
        chk_out = mcp.call("check", {})
        rep_after["raw"]["diff_project"] = diff_out
        rep_after["raw"]["ci_snapshot"] = snap_out
        rep_after["raw"]["ci_check"] = chk_out
        DIFF_TXT.write_text(diff_out.strip() + "\n")

    AFTER_ANALYSIS.write_text(json.dumps(rep_after, indent=2) + "\n")

    renders_dir = HERE / "renders"
    if renders_dir.exists():
        shutil.rmtree(renders_dir)
    snap_file = HERE / "after-rescued.daw.snapshot.json"
    if snap_file.exists():
        snap_file.unlink()

    print(f"Before: {dur_before}s | After: {dur_after}s")
    print("BEFORE metrics:", json.dumps(rep_before["metrics"], indent=2))
    print("AFTER  metrics:", json.dumps(rep_after["metrics"], indent=2))
    print("\n--- BEFORE MIX ---\n" + rep_before["raw"]["analyze_mix"])
    print("\n--- BEFORE ARR ---\n" + rep_before["raw"]["analyze_arrangement"])
    print("\n--- AFTER MIX ---\n" + rep_after["raw"]["analyze_mix"])
    print("\n--- AFTER ARR ---\n" + rep_after["raw"]["analyze_arrangement"])
    print("\n--- DIFF_PROJECT ---\n" + diff_out)
    print("\n--- CI CHECK ---\n" + chk_out)


if __name__ == "__main__":
    main()
