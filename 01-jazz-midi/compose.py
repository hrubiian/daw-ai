#!/usr/bin/env python3
"""Example 1: Blue Neon Express — Expressive Frontier-Model Jazz MIDI.

Composes a 56-bar (~68s) uptempo hard-bop jazz tune in D minor (216 BPM, 4/4)
with SFZ drums, upright bass, upright piano, alto sax, bari sax, trumpet, and
trombone. Features pattern swing (0.58), micro-timed comping & phrasing,
velocity curves, pitch-bend brass falls/scoops, CC11/CC64 expression, and a
ritardando tag.
"""

from __future__ import annotations

import json
import random
import shutil
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "showcase" / "_tools"))

from mcp_helper import render_mp3, verify_project  # noqa: E402

HERE = Path(__file__).resolve().parent
PROJECT_PATH = HERE / "midnight-express.daw.json"
MP3_PATH = HERE / "midnight-express.mp3"
ANALYSIS_PATH = HERE / "analysis.json"

BAR = 480
BEAT = 120
TOTAL_BARS = 56
BPM = 216.0

rng = random.Random(20261201)


def n(pitch: int, tick: int, dur: int, vel: int, micro: int = 0) -> dict:
    return {
        "pitch": max(12, min(120, int(pitch))),
        "tick": max(0, int(tick) + int(micro)),
        "duration": max(10, int(dur)),
        "vel": max(18, min(127, int(vel))),
    }


def jv(base: int, spread: int = 6) -> int:
    return max(20, min(127, base + rng.randint(-spread, spread)))


def ht(spread: int = 4) -> int:
    return rng.randint(-spread, spread)


FORM_16 = [
    ("Dm9",    38, [53, 55, 57, 60, 64]),
    ("Dm9",    38, [53, 55, 57, 60, 64]),
    ("Em7b5",  40, [55, 58, 62, 64]),
    ("A7alt",  33, [55, 58, 61, 64]),
    ("Dm9",    38, [53, 55, 57, 60, 64]),
    ("Gm9",    43, [53, 57, 58, 62]),
    ("C9",     36, [52, 55, 58, 62]),
    ("Fmaj9",  41, [52, 55, 57, 60, 64]),
    ("Gm9",    43, [53, 57, 58, 62]),
    ("C9",     36, [52, 55, 58, 62]),
    ("Fmaj9",  41, [52, 55, 57, 60, 64]),
    ("Bbmaj7", 34, [50, 53, 57, 60]),
    ("Em7b5",  40, [55, 58, 62, 64]),
    ("A7b9",   33, [55, 58, 61, 64]),
    ("Dm9",    38, [53, 55, 57, 60, 64]),
    ("A7alt",  33, [55, 58, 61, 64]),
]


def chord_at(bar: int):
    if bar < 8:
        intro_map = [0, 0, 2, 3, 0, 5, 2, 3]
        return FORM_16[intro_map[bar]]
    if bar < 24:
        return FORM_16[bar - 8]
    if bar < 40:
        return FORM_16[bar - 24]
    if bar < 52:
        return FORM_16[(bar - 40 + 4) % 16]
    tag_map = [12, 13, 0, 0]
    return FORM_16[tag_map[bar - 52]]


def make_pattern(
    pid: str,
    name: str,
    bars: int,
    notes: list[dict],
    *,
    swing: float = 0.58,
    legato: bool = False,
    pitch_bends: list[dict] | None = None,
    cc_events: list[dict] | None = None,
) -> dict:
    return {
        "type": "piano_roll",
        "id": pid,
        "name": name,
        "bars": bars,
        "ticks_per_bar": BAR,
        "notes": sorted(notes, key=lambda x: (x["tick"], x["pitch"])),
        "legato": legato,
        "swing": swing,
        "pitch_bends": pitch_bends or [],
        "cc_events": cc_events or [],
    }


def build_cymbals_pattern(pid: str, name: str, start_bar: int, bars: int, energy: str) -> dict:
    notes = []
    for b in range(bars):
        abs_b = start_bar + b
        off = b * BAR
        ride_base = 78 if energy == "intro" else (92 if energy == "head" else 102)
        for t, acc in [(0, 6), (120, 2), (180, -10), (240, 8), (360, 2), (420, -8)]:
            notes.append(n(51, off + t, 85, jv(ride_base + acc, 5), micro=rng.randint(1, 5)))
        hh_vel = 64 if energy == "intro" else 80
        notes.append(n(44, off + 120, 45, jv(hh_vel, 4), micro=rng.randint(-2, 4)))
        notes.append(n(44, off + 360, 45, jv(hh_vel + 4, 4), micro=rng.randint(-2, 4)))
        if abs_b in (8, 24, 32, 40, 48):
            notes.append(n(49, off, 180, jv(98 if abs_b >= 40 else 86, 4)))
        if energy == "tag" and b >= 2:
            if b == 3:
                notes = [x for x in notes if x["tick"] < off + 120]
                notes.append(n(49, off, 360, 84))
    return make_pattern(pid, name, bars, notes, swing=0.58)


def build_shells_pattern(pid: str, name: str, start_bar: int, bars: int, energy: str) -> dict:
    notes = []
    for b in range(bars):
        abs_b = start_bar + b
        off = b * BAR
        kick_v = 48 if energy == "intro" else (58 if energy == "head" else 68)
        notes.append(n(36, off + 0, 50, jv(kick_v, 4), micro=ht(3)))
        notes.append(n(36, off + 240, 50, jv(kick_v - 4, 4), micro=ht(3)))
        if energy in ("solo", "shout") and b % 2 == 1:
            notes.append(n(36, off + 420, 45, jv(80, 6), micro=ht(4)))
        if energy == "intro":
            notes.append(n(37, off + 180, 35, jv(46, 5), micro=ht(4)))
            if b % 2 == 1:
                notes.append(n(38, off + 420, 30, jv(34, 4), micro=ht(4)))
        elif energy in ("head", "solo"):
            notes.append(n(38, off + 180, 35, jv(48, 7), micro=ht(4)))
            notes.append(n(38, off + 300, 30, jv(36, 6), micro=ht(4)))
            if b % 4 == 3:
                notes.append(n(38, off + 360, 35, jv(72, 5), micro=ht(3)))
                notes.append(n(38, off + 420, 35, jv(86, 5), micro=ht(3)))
                notes.append(n(47, off + 440, 40, jv(82, 5), micro=ht(3)))
        elif energy == "shout":
            notes.append(n(38, off + 120, 40, jv(70, 6), micro=ht(3)))
            notes.append(n(38, off + 360, 40, jv(80, 6), micro=ht(3)))
            if b % 2 == 0:
                notes.append(n(38, off + 180, 30, jv(50, 5), micro=ht(4)))
            if b in (3, 7, 11):
                notes.append(n(45, off + 300, 45, jv(90, 4), micro=ht(3)))
                notes.append(n(41, off + 360, 45, jv(94, 4), micro=ht(3)))
                notes.append(n(38, off + 420, 45, jv(104, 4), micro=ht(3)))
        elif energy == "tag":
            if b < 2:
                notes.append(n(38, off + 180, 30, 48))
                notes.append(n(38, off + 420, 30, 56))
            elif b == 2:
                notes.append(n(38, off + 240, 40, 64))
            else:
                notes.append(n(36, off + 0, 90, 74))
        if abs_b in (7, 23, 39):
            notes.append(n(38, off + 420, 40, 92))
    return make_pattern(pid, name, bars, notes, swing=0.58)


def build_bass_pattern(pid: str, name: str, start_bar: int, bars: int, energy: str) -> dict:
    notes = []
    for b in range(bars):
        abs_b = start_bar + b
        off = b * BAR
        _, root, chord = chord_at(abs_b)
        _, next_root, _ = chord_at(min(TOTAL_BARS - 1, abs_b + 1))
        third = chord[0] - 12 if chord[0] - 12 >= 26 else chord[0]
        fifth = root + 7
        approach = next_root - 1 if (b % 2 == 0) else next_root + 1
        if energy == "tag" and b == 3:
            notes.append(n(26, off, 420, 92))
            break
        if energy == "intro" and b < 4:
            notes.append(n(root, off + 0, 210, jv(84, 5), micro=ht(3)))
            notes.append(n(fifth, off + 240, 200, jv(78, 5), micro=ht(3)))
        else:
            line = [root, third, fifth, approach]
            if b % 4 == 2:
                line = [root, root + 2, third, fifth]
            vel_base = 86 if energy == "intro" else (94 if energy == "head" else 102)
            for idx, p in enumerate(line):
                while p < 26:
                    p += 12
                while p > 52:
                    p -= 12
                dur = 112 if idx < 3 else 108
                notes.append(
                    n(p, off + idx * BEAT, dur, jv(vel_base + (4 if idx in (0, 2) else 0), 5), micro=ht(4))
                )
            if energy in ("solo", "shout") and b % 3 == 1:
                notes.append(n(max(28, approach - 2), off + 420, 48, jv(68, 5), micro=ht(4)))
    return make_pattern(pid, name, bars, notes, swing=0.58)


def build_piano_pattern(pid: str, name: str, start_bar: int, bars: int, energy: str) -> dict:
    notes = []
    ccs = []
    for b in range(bars):
        abs_b = start_bar + b
        off = b * BAR
        _, _, chord = chord_at(abs_b)
        if energy == "tag" and b == 3:
            for i, p in enumerate([50, 53, 57, 60, 64, 69]):
                notes.append(n(p, off + i * 6, 440, 84))
            ccs.append({"tick": off, "cc": 64, "value": 115})
            ccs.append({"tick": off + 450, "cc": 64, "value": 0})
            break
        rhythm_sets = [
            [(60, 55, 78), (300, 110, 84)],
            [(180, 65, 82), (420, 75, 76)],
            [(0, 95, 86), (180, 55, 74), (360, 80, 80)],
            [(120, 60, 80), (300, 50, 76), (420, 90, 84)],
        ]
        hits = rhythm_sets[(abs_b + (1 if energy == "solo" else 0)) % len(rhythm_sets)]
        vel_shift = -4 if energy == "intro" else (4 if energy == "shout" else 0)
        for t, dur, v in hits:
            voicing = chord if energy != "shout" else chord + [chord[0] + 12]
            layback = rng.randint(1, 5)
            for i, p in enumerate(voicing):
                notes.append(n(p, off + t + layback + i * 3, dur, jv(v + vel_shift, 6)))
            ccs.append({"tick": off + t, "cc": 64, "value": 100})
            ccs.append({"tick": off + t + dur + 14, "cc": 64, "value": 0})
    return make_pattern(pid, name, bars, notes, swing=0.58, cc_events=ccs)


def build_head_and_solo():
    alto_head_notes = [
        n(62, 60, 50, 90, ht(4)), n(65, 120, 55, 98, ht(3)), n(69, 180, 150, 110, ht(4)), n(67, 360, 55, 96, ht(4)), n(65, 420, 85, 100, ht(3)),
        n(64, 480 + 60, 55, 94, ht(4)), n(62, 480 + 120, 175, 104, ht(3)),
        n(64, 960 + 60, 50, 92, ht(4)), n(67, 960 + 120, 55, 100, ht(3)), n(70, 960 + 180, 140, 112, ht(4)), n(69, 960 + 360, 55, 98, ht(4)), n(67, 960 + 420, 75, 102, ht(3)),
        n(65, 1440 + 60, 50, 96, ht(4)), n(64, 1440 + 120, 55, 100, ht(3)), n(61, 1440 + 180, 180, 106, ht(4)),
        n(62, 1920 + 60, 50, 92, ht(4)), n(65, 1920 + 120, 55, 102, ht(3)), n(69, 1920 + 180, 110, 114, ht(4)), n(72, 1920 + 300, 110, 116, ht(3)),
        n(70, 2400 + 0, 100, 106, ht(3)), n(69, 2400 + 120, 55, 98, ht(4)), n(67, 2400 + 180, 55, 96, ht(4)), n(65, 2400 + 240, 140, 102, ht(3)),
        n(64, 2880 + 60, 50, 94, ht(4)), n(67, 2880 + 120, 55, 100, ht(3)), n(70, 2880 + 180, 120, 110, ht(4)), n(69, 2880 + 360, 80, 102, ht(3)),
        n(67, 3360 + 0, 55, 98, ht(3)), n(65, 3360 + 60, 55, 94, ht(4)), n(64, 3360 + 120, 210, 106, ht(3)),
        n(67, 3840 + 180, 95, 102, ht(4)), n(70, 3840 + 300, 55, 106, ht(3)), n(69, 3840 + 360, 55, 102, ht(4)), n(67, 3840 + 420, 90, 100, ht(3)),
        n(65, 4320 + 60, 55, 96, ht(4)), n(64, 4320 + 120, 165, 104, ht(3)), n(67, 4320 + 360, 95, 98, ht(4)),
        n(69, 4800 + 0, 110, 108, ht(3)), n(67, 4800 + 120, 55, 98, ht(4)), n(65, 4800 + 180, 55, 96, ht(4)), n(64, 4800 + 240, 150, 104, ht(3)),
        n(62, 5280 + 120, 210, 100, ht(3)),
        n(64, 5760 + 60, 50, 96, ht(4)), n(67, 5760 + 120, 55, 102, ht(3)), n(70, 5760 + 180, 145, 112, ht(4)), n(69, 5760 + 360, 80, 104, ht(3)),
        n(67, 6240 + 0, 55, 100, ht(3)), n(65, 6240 + 60, 55, 98, ht(4)), n(64, 6240 + 120, 55, 96, ht(4)), n(61, 6240 + 180, 180, 108, ht(3)),
        n(62, 6720 + 0, 260, 110, ht(3)),
    ]
    alto_head_cc = [
        {"tick": 180, "cc": 11, "value": 96}, {"tick": 300, "cc": 11, "value": 118},
        {"tick": 1920 + 180, "cc": 11, "value": 98}, {"tick": 1920 + 300, "cc": 11, "value": 124},
        {"tick": 6720, "cc": 11, "value": 120}, {"tick": 6980, "cc": 11, "value": 90},
    ]
    alto_head_pb = [
        {"tick": 170, "cents": -80.0}, {"tick": 195, "cents": 0.0},
        {"tick": 1920 + 290, "cents": -65.0}, {"tick": 1920 + 315, "cents": 0.0},
    ]

    tpt_head_notes = [
        n(65, 180, 145, 94, ht(4)), n(64, 360, 55, 88, ht(4)), n(62, 420, 80, 90, ht(3)),
        n(65, 480 + 300, 55, 94, ht(4)), n(69, 480 + 360, 55, 100, ht(3)), n(67, 480 + 420, 80, 96, ht(4)),
        n(67, 1440 + 300, 55, 96, ht(4)), n(65, 1440 + 360, 55, 94, ht(3)), n(64, 1440 + 420, 90, 98, ht(4)),
        n(65, 1920 + 180, 110, 98, ht(3)), n(69, 1920 + 300, 110, 104, ht(4)),
        n(67, 2400 + 0, 95, 96, ht(3)),
        n(69, 3360 + 300, 55, 98, ht(4)), n(67, 3360 + 360, 55, 96, ht(3)), n(65, 3360 + 420, 90, 100, ht(4)),
        n(62, 3840 + 180, 95, 92, ht(4)), n(65, 3840 + 300, 55, 96, ht(3)),
        n(65, 4800 + 0, 110, 98, ht(3)), n(64, 4800 + 120, 55, 90, ht(4)),
        n(65, 5280 + 120, 195, 96, ht(3)),
        n(67, 5760 + 180, 130, 100, ht(4)),
        n(64, 6240 + 180, 165, 98, ht(3)),
        n(65, 6720 + 0, 220, 104, ht(3)),
    ]
    tpt_head_pb = [
        {"tick": 6240 + 310, "cents": 0.0}, {"tick": 6240 + 350, "cents": -180.0}, {"tick": 6240 + 365, "cents": 0.0},
    ]

    bone_head_notes = [
        n(50, 480 + 240, 80, 88, ht(4)), n(48, 480 + 360, 100, 92, ht(4)),
        n(49, 1440 + 180, 160, 94, ht(3)),
        n(50, 2400 + 180, 110, 92, ht(4)), n(48, 2880 + 180, 110, 92, ht(4)),
        n(48, 3360 + 120, 180, 96, ht(3)),
        n(50, 3840 + 180, 130, 94, ht(4)), n(48, 4320 + 120, 150, 92, ht(3)),
        n(53, 5280 + 120, 190, 96, ht(3)),
        n(49, 6240 + 180, 160, 96, ht(4)),
        n(50, 6720 + 0, 230, 102, ht(3)),
    ]
    bari_head_notes = [
        n(38, 480 + 240, 90, 86, ht(4)), n(36, 480 + 360, 100, 90, ht(4)),
        n(45, 1440 + 180, 160, 92, ht(3)),
        n(43, 2400 + 180, 110, 90, ht(4)), n(48, 2880 + 180, 110, 90, ht(4)),
        n(41, 3360 + 120, 180, 94, ht(3)),
        n(43, 3840 + 180, 130, 92, ht(4)), n(48, 4320 + 120, 150, 90, ht(3)),
        n(46, 5280 + 120, 190, 94, ht(3)),
        n(45, 6240 + 180, 160, 94, ht(4)),
        n(38, 6720 + 0, 230, 100, ht(3)),
    ]

    alto_solo_notes = [
        n(62, 60, 50, 98, ht(4)), n(65, 120, 55, 104, ht(3)), n(69, 180, 55, 110, ht(4)), n(72, 240, 110, 116, ht(3)),
        n(70, 360, 55, 106, ht(4)), n(69, 420, 55, 102, ht(4)),
        n(67, 480 + 0, 36, 100, ht(3)), n(69, 480 + 40, 36, 104, ht(3)), n(67, 480 + 80, 36, 98, ht(3)),
        n(65, 480 + 120, 110, 106, ht(4)), n(62, 480 + 240, 135, 98, ht(4)),
        n(64, 960 + 120, 55, 100, ht(3)), n(70, 960 + 180, 160, 114, ht(4)), n(69, 960 + 360, 55, 104, ht(4)), n(67, 960 + 420, 55, 100, ht(3)),
        n(66, 1440 + 0, 55, 102, ht(3)), n(65, 1440 + 60, 55, 104, ht(4)), n(64, 1440 + 120, 55, 106, ht(3)),
        n(61, 1440 + 180, 160, 112, ht(4)),
        n(69, 1920 + 60, 55, 108, ht(4)), n(72, 1920 + 120, 165, 118, ht(3)), n(70, 1920 + 300, 55, 110, ht(4)), n(69, 1920 + 360, 100, 106, ht(3)),
        n(67, 2400 + 0, 36, 104, ht(3)), n(69, 2400 + 40, 36, 106, ht(3)), n(67, 2400 + 80, 36, 102, ht(3)),
        n(65, 2400 + 120, 55, 100, ht(4)), n(62, 2400 + 180, 55, 98, ht(4)), n(65, 2400 + 240, 140, 106, ht(3)),
        n(64, 2880 + 120, 55, 100, ht(3)), n(67, 2880 + 180, 55, 106, ht(4)), n(70, 2880 + 240, 105, 112, ht(3)), n(72, 2880 + 360, 105, 116, ht(4)),
        n(69, 3360 + 0, 110, 110, ht(3)), n(67, 3360 + 120, 55, 98, ht(4)), n(64, 3360 + 180, 195, 104, ht(4)),
    ]
    alto_solo_pb = [
        {"tick": 230, "cents": -100.0}, {"tick": 260, "cents": 0.0},
        {"tick": 1920 + 110, "cents": -90.0}, {"tick": 1920 + 140, "cents": 0.0},
        {"tick": 3360 + 310, "cents": 0.0}, {"tick": 3360 + 360, "cents": -160.0}, {"tick": 3360 + 380, "cents": 0.0},
    ]
    alto_solo_cc = [
        {"tick": 0, "cc": 11, "value": 100}, {"tick": 240, "cc": 11, "value": 124},
        {"tick": 1920 + 120, "cc": 11, "value": 126}, {"tick": 3360 + 180, "cc": 11, "value": 98},
    ]

    tpt_solo_notes = [
        n(67, 0, 110, 110, ht(3)), n(70, 120, 55, 104, ht(4)), n(69, 180, 145, 112, ht(4)), n(67, 360, 95, 100, ht(3)),
        n(65, 480 + 60, 45, 96, ht(4)), n(64, 480 + 180, 140, 106, ht(3)),
        n(60, 960 + 120, 55, 94, ht(4)), n(64, 960 + 180, 55, 100, ht(3)), n(67, 960 + 240, 110, 108, ht(4)), n(69, 960 + 360, 105, 112, ht(3)),
        n(70, 1440 + 0, 210, 116, ht(3)),
        n(67, 1920 + 60, 50, 100, ht(4)), n(64, 1920 + 120, 55, 98, ht(3)), n(67, 1920 + 180, 55, 104, ht(4)), n(70, 1920 + 240, 145, 112, ht(3)),
        n(68, 2400 + 60, 55, 106, ht(4)), n(67, 2400 + 120, 55, 102, ht(3)), n(64, 2400 + 180, 55, 98, ht(4)), n(61, 2400 + 240, 160, 108, ht(3)),
        n(62, 2880 + 60, 50, 98, ht(4)), n(65, 2880 + 120, 55, 104, ht(3)), n(69, 2880 + 180, 110, 112, ht(4)), n(67, 2880 + 300, 55, 104, ht(3)),
        n(69, 3360 + 180, 55, 108, ht(4)), n(70, 3360 + 300, 55, 114, ht(3)), n(69, 3360 + 420, 55, 118, ht(4)),
    ]
    tpt_solo_pb = [
        {"tick": 480 + 280, "cents": 0.0}, {"tick": 480 + 330, "cents": -240.0}, {"tick": 480 + 350, "cents": 0.0},
        {"tick": 1440 + 170, "cents": 0.0}, {"tick": 1440 + 225, "cents": -260.0}, {"tick": 1440 + 245, "cents": 0.0},
    ]

    # Alto trades 2-bar fills inside Trumpet solo (bars 34-35 & 38-39) so dialogue feels alive
    alto_trade = [
        n(69, 2 * BAR + 120, 55, 104, ht(3)), n(67, 2 * BAR + 180, 55, 100, ht(4)), n(65, 2 * BAR + 240, 140, 106, ht(3)),
        n(62, 3 * BAR + 60, 50, 96, ht(4)), n(65, 3 * BAR + 120, 150, 106, ht(3)),
        n(69, 6 * BAR + 180, 110, 108, ht(3)), n(72, 6 * BAR + 300, 110, 112, ht(4)),
        n(70, 7 * BAR + 0, 110, 106, ht(3)), n(69, 7 * BAR + 180, 150, 112, ht(3)),
    ]

    # SHOUT CHORUS (bars 40..51, 12 bars) — active horn soli across every bar
    alto_shout, tpt_shout, bone_shout, bari_shout = [], [], [], []
    bone_shout_pb = []
    tpt_shout_pb = []
    for b in range(12):
        off = b * BAR
        if b % 4 in (0, 1):
            for tick, dur, v in [(0, 95, 114), (180, 65, 110), (300, 130, 118)]:
                tpt_shout.append(n(69 if b % 2 == 0 else 70, off + tick, dur, v, ht(3)))
                alto_shout.append(n(65 if b % 2 == 0 else 67, off + tick, dur, v + 4, ht(3)))
                bone_shout.append(n(53 if b % 2 == 0 else 52, off + tick, dur, v - 4, ht(3)))
                bari_shout.append(n(45 if b % 2 == 0 else 43, off + tick, dur, v - 4, ht(3)))
            if b % 4 == 1:
                bone_shout_pb.extend([
                    {"tick": off + 270, "cents": -220.0},
                    {"tick": off + 305, "cents": 0.0},
                    {"tick": off + 410, "cents": 0.0},
                    {"tick": off + 455, "cents": -260.0},
                    {"tick": off + 470, "cents": 0.0},
                ])
                tpt_shout_pb.extend([
                    {"tick": off + 390, "cents": 0.0},
                    {"tick": off + 445, "cents": -280.0},
                    {"tick": off + 465, "cents": 0.0},
                ])
        elif b == 11:
            for tick, dur, v in [(0, 120, 120), (180, 140, 124)]:
                tpt_shout.append(n(70, off + tick, dur, v, ht(3)))
                alto_shout.append(n(69, off + tick, dur, v + 2, ht(3)))
                bone_shout.append(n(55, off + tick, dur, v - 2, ht(3)))
                bari_shout.append(n(45, off + tick, dur, v - 2, ht(3)))
        else:
            alto_shout.extend([
                n(65, off + 60, 50, 112, ht(3)), n(69, off + 120, 55, 116, ht(4)),
                n(72, off + 180, 120, 122, ht(3)), n(70, off + 360, 95, 114, ht(4)),
            ])
            tpt_shout.extend([
                n(62, off + 60, 50, 102, ht(4)), n(65, off + 120, 55, 108, ht(3)),
                n(69, off + 180, 110, 114, ht(4)), n(67, off + 360, 80, 106, ht(3)),
            ])
            bone_shout.append(n(50, off + 180, 130, 106, ht(4)))
            bari_shout.append(n(38, off + 180, 130, 104, ht(4)))

    alto_tag = [n(69, 0, 110, 106), n(67, 180, 95, 100), n(65, 480 + 180, 140, 104), n(64, 960 + 0, 420, 100)]
    tpt_tag = [n(65, 0, 110, 96), n(64, 180, 95, 90), n(61, 480 + 180, 140, 94), n(69, 960 + 0, 420, 90)]
    bone_tag = [n(53, 960 + 0, 420, 88)]
    bari_tag = [n(50, 960 + 0, 420, 88)]

    return {
        "alto_head": make_pattern("p_alto_head", "Alto Head", 16, alto_head_notes, swing=0.58, legato=True, pitch_bends=alto_head_pb, cc_events=alto_head_cc),
        "tpt_head": make_pattern("p_tpt_head", "Trumpet Head", 16, tpt_head_notes, swing=0.58, legato=True, pitch_bends=tpt_head_pb),
        "bone_head": make_pattern("p_bone_head", "Trombone Head", 16, bone_head_notes, swing=0.58),
        "bari_head": make_pattern("p_bari_head", "Bari Head", 16, bari_head_notes, swing=0.58),
        "alto_solo": make_pattern("p_alto_solo", "Alto Solo", 8, alto_solo_notes, swing=0.58, legato=True, pitch_bends=alto_solo_pb, cc_events=alto_solo_cc),
        "alto_trade": make_pattern("p_alto_trade", "Alto Trading", 8, alto_trade, swing=0.58, legato=True),
        "tpt_solo": make_pattern("p_tpt_solo", "Trumpet Solo", 8, tpt_solo_notes, swing=0.58, legato=True, pitch_bends=tpt_solo_pb),
        "alto_shout": make_pattern("p_alto_shout", "Alto Shout", 12, alto_shout, swing=0.58, legato=True),
        "tpt_shout": make_pattern("p_tpt_shout", "Trumpet Shout", 12, tpt_shout, swing=0.58, legato=True, pitch_bends=tpt_shout_pb),
        "bone_shout": make_pattern("p_bone_shout", "Trombone Shout", 12, bone_shout, swing=0.58, pitch_bends=bone_shout_pb),
        "bari_shout": make_pattern("p_bari_shout", "Bari Shout", 12, bari_shout, swing=0.58),
        "alto_tag": make_pattern("p_alto_tag", "Alto Tag", 4, alto_tag, swing=0.58, legato=True),
        "tpt_tag": make_pattern("p_tpt_tag", "Trumpet Tag", 4, tpt_tag, swing=0.58, legato=True),
        "bone_tag": make_pattern("p_bone_tag", "Trombone Tag", 4, bone_tag, swing=0.58),
        "bari_tag": make_pattern("p_bari_tag", "Bari Tag", 4, bari_tag, swing=0.58),
    }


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


def build_project() -> dict:
    patterns = []
    arrangement = []

    sections = [
        ("intro", 0, 8, "intro"),
        ("head", 8, 16, "head"),
        ("solo", 24, 16, "solo"),
        ("shout", 40, 12, "shout"),
        ("tag", 52, 4, "tag"),
    ]
    cym_pids, shl_pids, bas_pids, pno_pids = [], [], [], []
    for key, sbar, length, energy in sections:
        pc = build_cymbals_pattern(f"p_cym_{key}", f"Cymbals {key}", sbar, length, energy)
        ps = build_shells_pattern(f"p_shl_{key}", f"Shells {key}", sbar, length, energy)
        pb = build_bass_pattern(f"p_bas_{key}", f"Bass {key}", sbar, length, energy)
        pp = build_piano_pattern(f"p_pno_{key}", f"Piano {key}", sbar, length, energy)
        patterns.extend([pc, ps, pb, pp])
        cym_pids.append(pc["id"])
        shl_pids.append(ps["id"])
        bas_pids.append(pb["id"])
        pno_pids.append(pp["id"])
        arrangement.extend([
            {"track": "drums_cymbals", "pattern": pc["id"], "bar": sbar, "len_bars": length},
            {"track": "drums_shells", "pattern": ps["id"], "bar": sbar, "len_bars": length},
            {"track": "bass", "pattern": pb["id"], "bar": sbar, "len_bars": length},
            {"track": "piano", "pattern": pp["id"], "bar": sbar, "len_bars": length},
        ])

    horns = build_head_and_solo()
    patterns.extend(horns.values())

    arrangement.extend([
        {"track": "alto_sax", "pattern": "p_alto_head", "bar": 8, "len_bars": 16},
        {"track": "trumpet", "pattern": "p_tpt_head", "bar": 8, "len_bars": 16},
        {"track": "trombone", "pattern": "p_bone_head", "bar": 8, "len_bars": 16},
        {"track": "bari_sax", "pattern": "p_bari_head", "bar": 8, "len_bars": 16},
        {"track": "alto_sax", "pattern": "p_alto_solo", "bar": 24, "len_bars": 8},
        {"track": "trumpet", "pattern": "p_tpt_solo", "bar": 32, "len_bars": 8},
        {"track": "alto_sax", "pattern": "p_alto_trade", "bar": 32, "len_bars": 8},
        {"track": "alto_sax", "pattern": "p_alto_shout", "bar": 40, "len_bars": 12},
        {"track": "trumpet", "pattern": "p_tpt_shout", "bar": 40, "len_bars": 12},
        {"track": "trombone", "pattern": "p_bone_shout", "bar": 40, "len_bars": 12},
        {"track": "bari_sax", "pattern": "p_bari_shout", "bar": 40, "len_bars": 12},
        {"track": "alto_sax", "pattern": "p_alto_tag", "bar": 52, "len_bars": 4},
        {"track": "trumpet", "pattern": "p_tpt_tag", "bar": 52, "len_bars": 4},
        {"track": "trombone", "pattern": "p_bone_tag", "bar": 52, "len_bars": 4},
        {"track": "bari_sax", "pattern": "p_bari_tag", "bar": 52, "len_bars": 4},
    ])

    tracks = [
        {
            "id": "drums_cymbals",
            "name": "Drums (Ride & Hats)",
            "type": "drum",
            "instrument": {"type": "sfz", "path": "../../assets/sfz/avl-drumkits/Black_Pearl_5pc.sfz"},
            "volume": 0.34,
            "pan": 0.32,
            "muted": False,
            "patterns": cym_pids,
            "effects": fx(reverb=0.14, eq_low_gain=-6.0, eq_high_gain=-1.0),
            "modulators": [],
        },
        {
            "id": "drums_shells",
            "name": "Drums (Shells)",
            "type": "drum",
            "instrument": {"type": "sfz", "path": "../../assets/sfz/avl-drumkits/Black_Pearl_5pc.sfz"},
            "volume": 0.44,
            "pan": -0.06,
            "muted": False,
            "patterns": shl_pids,
            "effects": fx(reverb=0.12, eq_low_gain=-1.5, comp_threshold=-16.0, comp_ratio=2.5),
            "modulators": [],
        },
        {
            "id": "bass",
            "name": "Upright Bass",
            "type": "melodic",
            "instrument": {"type": "sfz", "path": "../../assets/sfz/meatbass/Caravan_Meatbass.sfz"},
            "volume": 0.56,
            "pan": 0.0,
            "muted": False,
            "patterns": bas_pids,
            "effects": fx(reverb=0.03, eq_low_gain=1.0, eq_mid_gain=-2.0, eq_mid_freq=380.0, eq_high_gain=-3.5, comp_threshold=-18.0, comp_ratio=3.0),
            "modulators": [],
        },
        {
            "id": "piano",
            "name": "Upright Piano",
            "type": "melodic",
            "instrument": {"type": "sfz", "path": "../../assets/sfz/vsco2/UprightPiano.sfz"},
            "volume": 0.72,
            "pan": -0.44,
            "muted": False,
            "patterns": pno_pids,
            "effects": fx(reverb=0.18, eq_low_gain=-4.0, eq_mid_gain=-1.5, eq_mid_freq=900.0),
            "modulators": [],
            "volume_automation": [
                {"tick": 0, "gain": 0.74},
                {"tick": 8 * BAR, "gain": 0.62},
                {"tick": 24 * BAR, "gain": 0.66},
                {"tick": 40 * BAR, "gain": 0.60},
                {"tick": 52 * BAR, "gain": 0.72},
            ],
        },
        {
            "id": "alto_sax",
            "name": "Alto Sax",
            "type": "melodic",
            "instrument": {"type": "sfz", "path": "../../assets/sfz/weresax/Caravan_AltoSax.sfz"},
            "volume": 1.24,
            "pan": -0.10,
            "muted": False,
            "patterns": ["p_alto_head", "p_alto_solo", "p_alto_trade", "p_alto_shout", "p_alto_tag"],
            "effects": fx(reverb=0.25, eq_low_gain=-6.0, eq_mid_gain=2.5, eq_mid_freq=2200.0, eq_high_gain=1.5, comp_threshold=-24.0, comp_ratio=3.0, comp_attack_ms=8.0, comp_release_ms=90.0),
            "modulators": [],
            "volume_automation": [
                {"tick": 8 * BAR, "gain": 1.20},
                {"tick": 24 * BAR, "gain": 1.26},
                {"tick": 32 * BAR, "gain": 1.12},
                {"tick": 40 * BAR, "gain": 1.32},
                {"tick": 52 * BAR, "gain": 1.10},
            ],
        },
        {
            "id": "trumpet",
            "name": "Trumpet",
            "type": "melodic",
            "instrument": {"type": "sfz", "path": "../../assets/sfz/vsco2/Caravan_Trumpet.sfz"},
            "volume": 0.98,
            "pan": 0.34,
            "muted": False,
            "patterns": ["p_tpt_head", "p_tpt_solo", "p_tpt_shout", "p_tpt_tag"],
            "effects": fx(reverb=0.22, eq_low_gain=-6.0, eq_mid_gain=1.5, eq_mid_freq=2600.0, comp_threshold=-20.0, comp_ratio=2.5),
            "modulators": [],
            "volume_automation": [
                {"tick": 8 * BAR, "gain": 0.92},
                {"tick": 32 * BAR, "gain": 1.18},
                {"tick": 40 * BAR, "gain": 1.00},
                {"tick": 52 * BAR, "gain": 0.90},
            ],
        },
        {
            "id": "trombone",
            "name": "Trombone",
            "type": "melodic",
            "instrument": {"type": "sfz", "path": "../../assets/sfz/vsco2/Caravan_TromboneSolo.sfz"},
            "volume": 0.92,
            "pan": -0.50,
            "muted": False,
            "patterns": ["p_bone_head", "p_bone_shout", "p_bone_tag"],
            "effects": fx(reverb=0.20, eq_low_gain=-3.0, eq_mid_gain=1.0, eq_mid_freq=1100.0),
            "modulators": [],
        },
        {
            "id": "bari_sax",
            "name": "Baritone Sax",
            "type": "melodic",
            "instrument": {"type": "sfz", "path": "../../assets/sfz/bear-sax/Caravan_BariSax.sfz"},
            "volume": 0.70,
            "pan": 0.50,
            "muted": False,
            "patterns": ["p_bari_head", "p_bari_shout", "p_bari_tag"],
            "effects": fx(reverb=0.18, eq_low_gain=-2.0, eq_mid_gain=-1.0, eq_mid_freq=600.0),
            "modulators": [],
        },
    ]

    return {
        "version": "0.1",
        "project": {
            "name": "Blue Neon Express",
            "bpm": BPM,
            "time_signature": [4, 4],
            "key": "D",
            "scale": "minor",
            "swing": 0.0,
            "metronome": False,
            "humanize": 0.14,
            "timing": 0.06,
        },
        "tracks": tracks,
        "patterns": patterns,
        "arrangement": arrangement,
        "returns": {
            "reverb": {"gain": 0.85, "room_size": 0.48, "damping": 0.55, "width": 0.95, "low_cut_hz": 180.0, "high_cut_hz": 9000.0},
            "delay": {"gain": 0.5, "time_ms": 220, "feedback": 0.2},
        },
        "tempo_changes": [
            {"tick": 0, "bpm": BPM},
            {"tick": 52 * BAR, "bpm": 196.0, "ramp": True},
            {"tick": 54 * BAR, "bpm": 168.0, "ramp": True},
        ],
    }


def main() -> None:
    proj = build_project()
    PROJECT_PATH.write_text(json.dumps(proj, indent=2) + "\n")
    dur = render_mp3(PROJECT_PATH, MP3_PATH)
    report = verify_project(PROJECT_PATH, lead_track_id="alto_sax", check_tracks_span=(0, 32))
    report["duration_sec"] = dur
    ANALYSIS_PATH.write_text(json.dumps(report, indent=2) + "\n")
    renders_dir = HERE / "renders"
    if renders_dir.exists():
        shutil.rmtree(renders_dir)
    print(f"Duration: {dur}s")
    print("Metrics:", json.dumps(report["metrics"], indent=2))
    print("\n--- LISTEN ---\n" + report["raw"]["listen"])
    print("\n--- ANALYZE_MIX ---\n" + report["raw"]["analyze_mix"])
    print("\n--- ANALYZE_ARRANGEMENT ---\n" + report["raw"]["analyze_arrangement"])
    print("\n--- ANALYZE_GROOVE ---\n" + report["raw"]["analyze_groove"])
    print("\n--- ANALYZE_MELODY ---\n" + report["raw"].get("analyze_melody", ""))


if __name__ == "__main__":
    main()
