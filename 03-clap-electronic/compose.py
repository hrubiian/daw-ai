#!/usr/bin/env python3
"""Example 3: Solar Drift — Uplifting Melodic EDM / Progressive House.

124 BPM, 4/4, 32 bars (~62s) in A minor / C major (Fmaj7 -> G6 -> Am9 -> Em7).
Uses daw-mcp's Surge XT CLAP sound-design pipeline (`load_patch` ->
`describe_sound` -> `shape_sound` -> `audition_sound`), Room Reverb & Selene
CLAP FX inserts, LFO filter movement, a synthesized 4-bar noise riser, and
crisp studio-synthesized EDM drums.
"""

from __future__ import annotations

import json
import math
import random
import re
import shutil
import struct
import sys
import wave
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "showcase" / "_tools"))

from mcp_helper import McpClient, ffprobe_duration, render_mp3, verify_project  # noqa: E402

HERE = Path(__file__).resolve().parent
SAMPLES_DIR = HERE / "samples"
PROJECT_PATH = HERE / "solar-drift.daw.json"
MP3_PATH = HERE / "solar-drift.mp3"
ANALYSIS_PATH = HERE / "analysis.json"

BAR = 480
BEAT = 120
TOTAL_BARS = 32
BPM = 124.0

rng = random.Random(20261206)


def n(pitch: int, tick: int, dur: int, vel: int, micro: int = 0) -> dict:
    return {
        "pitch": max(24, min(108, int(pitch))),
        "tick": max(0, int(tick) + int(micro)),
        "duration": max(15, int(dur)),
        "vel": max(20, min(127, int(vel))),
    }


def jv(base: int, spread: int = 4) -> int:
    return max(24, min(127, base + rng.randint(-spread, spread)))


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


def write_stereo_wav(path: Path, frames_lr: list[tuple[float, float]], sr: int = 44100) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    buf = bytearray()
    for l_val, r_val in frames_lr:
        il = int(max(-0.98, min(0.98, l_val)) * 32767)
        ir = int(max(-0.98, min(0.98, r_val)) * 32767)
        buf.extend(struct.pack("<hh", il, ir))
    with wave.open(str(path), "wb") as wf:
        wf.setnchannels(2)
        wf.setsampwidth(2)
        wf.setframerate(sr)
        wf.writeframes(bytes(buf))


def generate_edm_samples() -> float:
    """Synthesize punchy 909/modern EDM kit & 4-bar sweep riser."""
    sr = 44100
    srng = random.Random(124124)

    # 1. EDM Kick (260 ms): fast pitch sweep 165 -> 46 Hz + snappy click
    kick_n = int(sr * 0.26)
    kick = []
    phase = 0.0
    for i in range(kick_n):
        t = i / sr
        freq = 46.0 + 119.0 * math.exp(-t * 34.0)
        phase += 2.0 * math.pi * freq / sr
        body = math.sin(phase) * math.exp(-t * 10.5)
        click = (srng.uniform(-1.0, 1.0) * 0.32 + math.sin(2.0 * math.pi * 2200.0 * t) * 0.25) * math.exp(-t * 180.0)
        fade = 1.0 if i < kick_n - 400 else (kick_n - i) / 400.0
        v = math.tanh((body * 0.92 + click) * 1.25) * fade
        kick.append((v, v))
    write_stereo_wav(SAMPLES_DIR / "edm_kick.wav", kick, sr)

    # 2. EDM Stereo Clap (190 ms): 3-tap micro-burst + wide tail
    clap_n = int(sr * 0.19)
    clap = []
    hp_l = hp_r = prev_l = prev_r = 0.0
    for i in range(clap_n):
        t = i / sr
        tap = 0.0
        for offset_ms in (0.0, 0.011, 0.023):
            dt = t - offset_ms
            if dt >= 0:
                tap += math.exp(-dt * 120.0)
        tail = math.exp(-t * 22.0) * 0.65
        env = min(1.0, tap * 0.65 + tail)
        wl = srng.uniform(-1.0, 1.0)
        wr = srng.uniform(-1.0, 1.0)
        # 1-pole high-pass ~700 Hz + light low-pass
        hp_l = 0.88 * (hp_l + wl - prev_l)
        hp_r = 0.88 * (hp_r + wr - prev_r)
        prev_l, prev_r = wl, wr
        fade = 1.0 if i < clap_n - 300 else (clap_n - i) / 300.0
        clap.append((hp_l * env * 0.72 * fade, hp_r * env * 0.72 * fade))
    write_stereo_wav(SAMPLES_DIR / "edm_clap.wav", clap, sr)

    # 3. EDM Buildup Snare (150 ms): 200 Hz punch + bright noise
    snare_n = int(sr * 0.15)
    snare = []
    hp_l = hp_r = prev_l = prev_r = 0.0
    for i in range(snare_n):
        t = i / sr
        tone = math.sin(2.0 * math.pi * (205.0 * math.exp(-t * 8.0) + 120.0) * t) * math.exp(-t * 26.0)
        wl = srng.uniform(-1.0, 1.0)
        wr = srng.uniform(-1.0, 1.0)
        hp_l = 0.86 * (hp_l + wl - prev_l)
        hp_r = 0.86 * (hp_r + wr - prev_r)
        prev_l, prev_r = wl, wr
        n_env = math.exp(-t * 28.0)
        fade = 1.0 if i < snare_n - 250 else (snare_n - i) / 250.0
        snare.append(((tone * 0.55 + hp_l * n_env * 0.55) * fade, (tone * 0.55 + hp_r * n_env * 0.55) * fade))
    write_stereo_wav(SAMPLES_DIR / "edm_snare.wav", snare, sr)

    # 4. Closed Hat (45 ms) & Open Hat (180 ms)
    for fname, dur_s, decay_r in [("edm_hat_closed.wav", 0.045, 95.0), ("edm_hat_open.wav", 0.18, 17.0)]:
        hn = int(sr * dur_s)
        hat = []
        hp1 = hp2 = p1 = p2 = 0.0
        for i in range(hn):
            t = i / sr
            wl = srng.uniform(-1.0, 1.0)
            wr = srng.uniform(-1.0, 1.0)
            hp1 = 0.72 * (hp1 + wl - p1)
            hp2 = 0.72 * (hp2 + wr - p2)
            p1, p2 = wl, wr
            fade = 1.0 if i < hn - 200 else (hn - i) / 200.0
            env = math.exp(-t * decay_r) * fade * 0.60
            hat.append((hp1 * env, hp2 * env))
        write_stereo_wav(SAMPLES_DIR / fname, hat, sr)

    # 5. 4-bar White-Noise Filter Sweep Riser (bars 8..11 = 4 * 4 * 60 / 124 = 7.7419 s)
    riser_sec = 4.0 * 4.0 * 60.0 / BPM
    rn = int(sr * riser_sec)
    riser = []
    lp_l = lp_r = bp_l = bp_r = 0.0
    for i in range(rn):
        frac = i / max(1, rn - 1)
        # Rising low-pass/band-pass sweep + swelling amplitude, sharp drop-cut at end
        cutoff = 0.03 + 0.55 * (frac ** 2.2)
        wl = srng.uniform(-1.0, 1.0)
        wr = srng.uniform(-1.0, 1.0)
        lp_l += cutoff * (wl - lp_l)
        lp_r += cutoff * (wr - lp_r)
        bp_l = 0.96 * (bp_l + lp_l) * 0.5
        bp_r = 0.96 * (bp_r + lp_r) * 0.5
        amp = (0.04 + 0.42 * (frac ** 2.0))
        if i > rn - 600:
            amp *= max(0.0, (rn - i) / 600.0)
        riser.append((lp_l * amp, lp_r * amp))
    riser_path = SAMPLES_DIR / "edm_riser.wav"
    write_stereo_wav(riser_path, riser, sr)
    return ffprobe_duration(riser_path)


# Uplifting A minor / C major progression: Fmaj7 -> G6 -> Am9 -> Em7
CHORDS_4 = [
    # (bass_root, pad_voicing, supersaw_voicing)
    (41, [53, 57, 60, 64], [53, 60, 64, 69]),   # Fmaj7
    (43, [55, 59, 62, 64], [55, 59, 62, 67]),   # G6
    (45, [57, 60, 64, 67], [57, 60, 64, 71]),   # Am9
    (40, [52, 55, 59, 62], [52, 59, 62, 67]),   # Em7
]


def build_base_project(riser_dur: float) -> dict:
    # 1. EDM Drums: Kick(36), Clap(39), Buildup Snare(38), Closed Hat(42), Open Hat(46)
    drum_notes = []
    for b in range(TOTAL_BARS):
        off = b * BAR
        if b < 8:
            # Intro: clean closed-hat pulse + light clap on bar 4..7
            for step in range(0, 480, 60):
                vel = 68 if step % 120 == 60 else 44
                drum_notes.append(n(42, off + step, 35, jv(vel, 4)))
            if b >= 4:
                drum_notes.append(n(39, off + 120, 80, 74))
                drum_notes.append(n(39, off + 360, 80, 78))
        elif 8 <= b <= 11:
            # 4-bar Buildup snare roll: 1/4 -> 1/8 -> 1/16 crescendo
            if b in (8, 9):
                for beat in range(4):
                    drum_notes.append(n(38, off + beat * 120, 60, 72 + (b - 8) * 14 + beat * 3))
            elif b == 10:
                for step in range(0, 480, 60):
                    drum_notes.append(n(38, off + step, 45, 84 + step // 24))
            else:
                for step in range(0, 420, 30):
                    drum_notes.append(n(38, off + step, 30, min(124, 86 + step // 12)))
                # Silence beat 4 last 16ths for dramatic drop breath!
                drum_notes.append(n(39, off + 360, 80, 118))
        elif 12 <= b <= 23 or 28 <= b <= 30:
            # Full Euphoric Drop!
            for beat in range(4):
                drum_notes.append(n(36, off + beat * 120, 95, jv(114, 3)))
                drum_notes.append(n(46, off + beat * 120 + 60, 85, jv(86, 4)))
            drum_notes.append(n(39, off + 120, 90, jv(104, 3)))
            drum_notes.append(n(39, off + 360, 90, jv(108, 3)))
            for step in range(0, 480, 60):
                if step % 120 == 0:
                    drum_notes.append(n(42, off + step, 35, jv(54, 4)))
            if b in (19, 23, 30):
                drum_notes.append(n(38, off + 390, 30, 92))
                drum_notes.append(n(38, off + 420, 30, 102))
                drum_notes.append(n(38, off + 450, 30, 114))
        elif 24 <= b <= 27:
            # Melodic Breakdown: hats on 24..26, quick snare pickup on bar 27
            if b < 27:
                for step in range(0, 480, 60):
                    drum_notes.append(n(42, off + step, 35, 50 if step % 120 == 60 else 36))
            else:
                for step in range(0, 420, 60):
                    drum_notes.append(n(38, off + step, 45, 76 + step // 10))
                drum_notes.append(n(39, off + 360, 80, 112))
        elif b == 31:
            drum_notes.append(n(36, off, 120, 110))
            drum_notes.append(n(46, off, 180, 92))

    # 2. Surge Bass (Lord Sawtooth): driving off-beat + melodic root bounce on Drops
    bass_notes = []
    for b in range(TOTAL_BARS):
        if not (12 <= b <= 23 or 28 <= b <= 31):
            continue
        off = b * BAR
        root, _, _ = CHORDS_4[b % 4]
        if b == 31:
            bass_notes.append(n(root, off, 420, 96))
            continue
        # Classic progressive house off-beat / dotted groove avoiding kick clash
        for t, dur, vel in [(60, 55, 102), (180, 55, 106), (270, 45, 88), (300, 55, 104), (420, 55, 108)]:
            p = root + 12 if t == 420 and b % 2 == 1 else root
            bass_notes.append(n(p, off + t, dur, jv(vel, 4)))

    # 3. Surge Warm Pad (MKS-70 Warm Pad): sustained chords throughout
    pad_notes = []
    for b in range(TOTAL_BARS):
        off = b * BAR
        _, voicing, _ = CHORDS_4[b % 4]
        if b == 31:
            for p in [57, 60, 64, 67, 72]:
                pad_notes.append(n(p, off, 440, 74))
            continue
        v = 70 if b < 8 else (84 if 12 <= b <= 23 or 28 <= b <= 30 else 76)
        for p in voicing:
            pad_notes.append(n(p, off, BAR - 15, jv(v, 3)))

    # 4. Surge Supersaw Chords (Anthemish 1): pumping progressive stabs on Drops
    chord_notes = []
    for b in range(TOTAL_BARS):
        if not (12 <= b <= 23 or 28 <= b <= 31):
            continue
        off = b * BAR
        _, _, saw_voicing = CHORDS_4[b % 4]
        if b == 31:
            for p in saw_voicing:
                chord_notes.append(n(p, off, 420, 88))
            continue
        # Classic progressive house rhythmic chord hits (1, 1&, 2&, 3&, 4&)
        for t, dur, vel in [(0, 80, 96), (90, 70, 86), (180, 85, 100), (300, 85, 98), (420, 55, 92)]:
            for p in saw_voicing:
                chord_notes.append(n(p, off + t, dur, jv(vel, 4)))

    # 5. Surge Euphoric Pluck Lead (Anjunabeats 2007): bright hook + arpeggiated intro + rests
    lead_notes = []
    # Recurring 4-note uplifting motif: E5(76) -> G5(79) -> A5(81) -> G5(79)
    for b in range(TOTAL_BARS):
        off = b * BAR
        if b < 8:
            # Sparkling intro arp over Fmaj7->G6->Am9->Em7
            _, _, saw_v = CHORDS_4[b % 4]
            arp = [saw_v[0] + 12, saw_v[1] + 12, saw_v[2] + 12, saw_v[3] + 12]
            for step, idx in [(0, 0), (90, 1), (180, 2), (270, 3), (360, 2), (420, 1)]:
                lead_notes.append(n(arp[idx], off + step, 65, jv(78 + b * 2, 4)))
        elif 8 <= b <= 11:
            # Buildup rising octave riff (with breath on bar 11 beat 4)
            end_t = 360 if b == 11 else 480
            for step in range(0, end_t, 60):
                p = 76 if step % 120 == 0 else (79 if b % 2 == 0 else 81)
                lead_notes.append(n(p, off + step, 45, min(122, 86 + (b - 8) * 8)))
        elif 12 <= b <= 23 or 28 <= b <= 30:
            # Drop Lead Hook — syncopated euphoric melody with breathing space on bar % 4 == 3!
            m_bar = b % 4
            if m_bar == 0:  # Fmaj7
                phrase = [(0, 76, 85, 108), (90, 79, 85, 112), (180, 81, 140, 118), (360, 79, 95, 110)]
            elif m_bar == 1:  # G6
                phrase = [(0, 79, 85, 112), (90, 81, 85, 114), (180, 83, 140, 120), (360, 79, 95, 110)]
            elif m_bar == 2:  # Am9 — soaring C6(84) peak!
                phrase = [(0, 81, 85, 114), (90, 83, 85, 116), (180, 84, 150, 122), (360, 81, 95, 112)]
            else:  # Em7 — gentle answer + breath rest (>= 180 ticks)
                phrase = [(0, 79, 105, 110), (120, 76, 150, 104)]
            for t, p, d, v in phrase:
                lead_notes.append(n(p, off + t, d, jv(v, 3)))
        elif 24 <= b <= 27:
            # Melodic breakdown echo
            if b in (24, 26):
                lead_notes.extend([n(76, off, 95, 92), n(79, off + 120, 95, 96), n(81, off + 240, 160, 100)])
            elif b == 25:
                lead_notes.append(n(79, off, 200, 90))
        elif b == 31:
            lead_notes.append(n(81, off, 380, 98))

    riser_start_sec = round(8.0 * 4.0 * 60.0 / BPM, 4)

    patterns = [
        {"type": "piano_roll", "id": "p_drums", "name": "EDM Kit", "bars": TOTAL_BARS, "ticks_per_bar": BAR, "notes": drum_notes, "legato": False, "swing": 0.0, "pitch_bends": [], "cc_events": []},
        {"type": "piano_roll", "id": "p_bass", "name": "Surge EDM Bass", "bars": TOTAL_BARS, "ticks_per_bar": BAR, "notes": bass_notes, "legato": False, "swing": 0.0, "pitch_bends": [], "cc_events": []},
        {"type": "piano_roll", "id": "p_pad", "name": "Surge Warm Pad", "bars": TOTAL_BARS, "ticks_per_bar": BAR, "notes": pad_notes, "legato": True, "swing": 0.0, "pitch_bends": [], "cc_events": []},
        {"type": "piano_roll", "id": "p_chords", "name": "Surge Supersaw Chords", "bars": TOTAL_BARS, "ticks_per_bar": BAR, "notes": chord_notes, "legato": False, "swing": 0.0, "pitch_bends": [], "cc_events": []},
        {"type": "piano_roll", "id": "p_lead", "name": "Surge Euphoric Pluck", "bars": TOTAL_BARS, "ticks_per_bar": BAR, "notes": lead_notes, "legato": False, "swing": 0.0, "pitch_bends": [], "cc_events": []},
    ]

    tracks = [
        {
            "id": "edm_drums",
            "name": "EDM Drums",
            "type": "drum",
            "instrument": {
                "type": "sampler",
                "pads": [
                    {"pitch": 36, "path": "samples/edm_kick.wav", "gain": 1.0},
                    {"pitch": 38, "path": "samples/edm_snare.wav", "gain": 0.85},
                    {"pitch": 39, "path": "samples/edm_clap.wav", "gain": 0.92},
                    {"pitch": 42, "path": "samples/edm_hat_closed.wav", "gain": 0.65},
                    {"pitch": 46, "path": "samples/edm_hat_open.wav", "gain": 0.72},
                ],
            },
            "volume": 0.56,
            "pan": 0.0,
            "muted": False,
            "patterns": ["p_drums"],
            "effects": fx(reverb=0.14, eq_low_gain=1.0, comp_threshold=-14.0, comp_ratio=3.0),
            "modulators": [],
        },
        {
            "id": "riser_fx",
            "name": "Sweep Riser",
            "type": "audio",
            "instrument": {"type": "audio_file", "path": ""},
            "volume": 0.42,
            "pan": 0.0,
            "muted": False,
            "patterns": [],
            "effects": fx(reverb=0.28, send_delay=0.24, eq_low_gain=-6.0),
            "modulators": [],
        },
    ]

    arrangement = [
        {"track": "edm_drums", "pattern": "p_drums", "bar": 0, "len_bars": TOTAL_BARS},
    ]

    return {
        "version": "0.1",
        "project": {
            "name": "Solar Drift",
            "bpm": BPM,
            "time_signature": [4, 4],
            "key": "A",
            "scale": "minor",
            "swing": 0.0,
            "metronome": False,
            "humanize": 0.04,
            "timing": 0.015,
        },
        "tracks": tracks,
        "patterns": patterns,
        "arrangement": arrangement,
        "audio_clips": [
            {
                "track": "riser_fx",
                "path": "samples/edm_riser.wav",
                "start_sec": riser_start_sec,
                "offset_sec": 0.0,
                "len_sec": round(riser_dur, 4),
                "gain": 1.0,
            }
        ],
        "returns": {
            "reverb": {"gain": 0.95, "room_size": 0.68, "damping": 0.44, "width": 1.0, "low_cut_hz": 200.0, "high_cut_hz": 10000.0},
            "delay": {"gain": 0.65, "time_ms": 363, "feedback": 0.34, "sync": "eighth_dotted", "mode": "ping_pong", "low_cut_hz": 280.0, "high_cut_hz": 7500.0},
        },
    }


def _extract_uid(text: str) -> str:
    m = re.search(r"\b(c\d+)\b", text)
    if m:
        return m.group(1)
    raise RuntimeError(f"Could not extract Surge uid from: {text}")


def design_surge_tracks_via_mcp() -> dict:
    design_log: dict = {"patches": [], "clap_fx": []}
    specs = [
        (
            "surge_bass",
            "Surge EDM Bass",
            "/usr/share/surge-xt/patches_factory/Basses/Lord Sawtooth.fxp",
            {"amp_decay": "240 ms", "amp_release": "90 ms"},
            2,
            "note",
        ),
        (
            "surge_pad",
            "Surge Warm Pad",
            "/usr/share/surge-xt/patches_factory/Pads/MKS-70 Warm Pad.fxp",
            {"amp_attack": "220 ms", "amp_release": "650 ms"},
            4,
            "chord",
        ),
        (
            "surge_chords",
            "Surge Supersaw Chords",
            "/usr/share/surge-xt/patches_factory/Polysynths/Anthemish 1.fxp",
            {"amp_decay": "280 ms", "amp_release": "220 ms"},
            4,
            "chord",
        ),
        (
            "surge_lead",
            "Surge Euphoric Pluck",
            "/usr/share/surge-xt/patches_3rdparty/Vincent Zauhar/Plucks/Anjunabeats 2007.fxp",
            {"amp_decay": "360 ms", "amp_release": "260 ms"},
            5,
            "line",
        ),
    ]

    with McpClient(PROJECT_PATH) as mcp:
        for _, name, patch_path, target_controls, octave, aud_kind in specs:
            load_res = mcp.call("load_patch", {"patch_path": patch_path, "name": name})
            summary_now = mcp.call("project_summary", {})
            m_uid = re.search(rf"{re.escape(name)}.*?uid[=:\s]+([a-zA-Z0-9_-]+)", summary_now, re.S)
            uid = m_uid.group(1) if m_uid else _extract_uid(load_res)
            desc_before = mcp.call("describe_sound", {"uid": uid})
            applied = {k: v for k, v in target_controls.items() if k in desc_before}
            shape_res = mcp.call("shape_sound", {"uid": uid, "controls": applied}) if applied else ""
            aud_res = mcp.call("audition_sound", {"uid": uid, "kind": aud_kind, "octave": octave})
            design_log["patches"].append({
                "name": name,
                "patch_path": patch_path,
                "uid": uid,
                "applied_controls": applied,
                "shape_result": shape_res.strip(),
                "audition_summary": aud_res.strip()[:280],
            })

        summary_final = mcp.call("project_summary", {})
        for tname, plugin_id in [
            ("Surge Warm Pad", "com.elephantdsp.roomreverb"),
            ("Surge Supersaw Chords", "com.elephantdsp.roomreverb"),
            ("Surge Euphoric Pluck", "com.auburnsounds.Selene"),
        ]:
            m_tid = re.search(rf"\b([a-zA-Z0-9_]+)\s+[\"']?{re.escape(tname)}", summary_final)
            if m_tid:
                tid = m_tid.group(1)
                fx_res = mcp.call("add_clap_fx", {"track_id": tid, "plugin_id": plugin_id})
                design_log["clap_fx"].append({"track": tid, "plugin_id": plugin_id, "result": fx_res.strip().splitlines()[0]})

    return design_log


def finalize_arrangement_and_mix() -> None:
    proj = json.loads(PROJECT_PATH.read_text())
    proj["patterns"] = [p for p in proj["patterns"] if not p["id"].endswith("_phrase") and p["id"] not in ("p1", "p2", "p3", "p4")]
    proj["arrangement"] = [a for a in proj["arrangement"] if not a["pattern"].endswith("_phrase")]

    specs = {
        "Surge EDM Bass": {
            "id": "surge_bass", "pattern": "p_bass", "volume": 0.64, "pan": 0.0,
            "effects": fx(reverb=0.0, cutoff=0.72, eq_low_gain=1.5, eq_high_gain=-4.0, comp_threshold=-18.0, comp_ratio=3.0),
            "modulators": [],
        },
        "Surge Warm Pad": {
            "id": "surge_pad", "pattern": "p_pad", "volume": 0.68, "pan": 0.0,
            "effects": fx(reverb=0.30, eq_low_gain=-6.5, eq_mid_gain=-1.5, eq_mid_freq=600.0),
            "modulators": [
                {"dest": "cutoff", "shape": "sine", "rate_hz": 0.18, "depth": 0.22, "phase": 0.0},
            ],
            "volume_automation": [
                {"tick": 0, "gain": 0.60},
                {"tick": 8 * BAR, "gain": 0.72},
                {"tick": 12 * BAR, "gain": 0.62},
                {"tick": 24 * BAR, "gain": 0.68},
                {"tick": 28 * BAR, "gain": 0.62},
            ],
        },
        "Surge Supersaw Chords": {
            "id": "surge_chords", "pattern": "p_chords", "volume": 0.36, "pan": 0.20,
            "effects": fx(reverb=0.26, send_delay=0.14, eq_low_gain=-7.0, eq_mid_gain=-2.0, eq_mid_freq=1000.0),
            "modulators": [],
        },
        "Surge Euphoric Pluck": {
            "id": "surge_lead", "pattern": "p_lead", "volume": 1.38, "pan": -0.06,
            "effects": fx(reverb=0.26, send_delay=0.32, cutoff=0.82, eq_low_gain=-6.0, eq_mid_gain=0.5, eq_mid_freq=2400.0, eq_high_gain=-1.0, comp_threshold=-22.0, comp_ratio=2.4),
            "modulators": [],
            "volume_automation": [
                {"tick": 0, "gain": 0.85},
                {"tick": 8 * BAR, "gain": 1.32},
                {"tick": 12 * BAR, "gain": 1.48},
                {"tick": 24 * BAR, "gain": 1.25},
                {"tick": 28 * BAR, "gain": 1.48},
            ],
        },
    }

    for tr in proj["tracks"]:
        sp = specs.get(tr["name"])
        if sp:
            tr["id"] = sp["id"]
            tr["patterns"] = [sp["pattern"]]
            tr["volume"] = sp["volume"]
            tr["pan"] = sp["pan"]
            tr["effects"] = sp["effects"]
            tr["modulators"] = sp["modulators"]
            if "volume_automation" in sp:
                tr["volume_automation"] = sp["volume_automation"]
            proj["arrangement"].append({
                "track": sp["id"],
                "pattern": sp["pattern"],
                "bar": 0,
                "len_bars": TOTAL_BARS,
            })

    PROJECT_PATH.write_text(json.dumps(proj, indent=2) + "\n")


def main() -> None:
    riser_dur = generate_edm_samples()
    base = build_base_project(riser_dur)
    PROJECT_PATH.write_text(json.dumps(base, indent=2) + "\n")

    design_log = design_surge_tracks_via_mcp()
    finalize_arrangement_and_mix()

    dur = render_mp3(PROJECT_PATH, MP3_PATH)
    report = verify_project(PROJECT_PATH, lead_track_id="surge_lead", check_tracks_span=(0, 32))
    report["duration_sec"] = dur
    report["sound_design"] = design_log
    ANALYSIS_PATH.write_text(json.dumps(report, indent=2) + "\n")

    renders_dir = HERE / "renders"
    if renders_dir.exists():
        shutil.rmtree(renders_dir)
    for bak in HERE.glob("*.bak"):
        bak.unlink()
    for lck in HERE.glob("*.lock"):
        lck.unlink()

    print(f"Duration: {dur}s")
    print("Metrics:", json.dumps(report["metrics"], indent=2))
    print("\n--- SOUND DESIGN ---\n", json.dumps(design_log, indent=2))
    print("\n--- LISTEN ---\n" + report["raw"]["listen"])
    print("\n--- ANALYZE_MIX ---\n" + report["raw"]["analyze_mix"])
    print("\n--- ANALYZE_ARRANGEMENT ---\n" + report["raw"]["analyze_arrangement"])
    print("\n--- ANALYZE_MELODY ---\n" + report["raw"].get("analyze_melody", ""))


if __name__ == "__main__":
    main()
