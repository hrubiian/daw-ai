#!/usr/bin/env python3
"""Example 6: Shibuya Voltage — Minimal & Dub Techno.

136 -> 138 BPM in F# minor (36 bars, ~63s). Focused on hypnotic groove,
negative space, tight punchy 909 kick + off-beat warehouse sub-rumble,
crisp minimal hats & rides, and three Surge XT CLAP synths (`Rubber Bass`,
`FM Pluck`, and `Old Skool Detroit Minor Stab`) shaped via `daw-mcp` and
washed through Room Reverb, Selene, and synced dotted-8th ping-pong delay.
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
PROJECT_PATH = HERE / "shibuya-voltage.daw.json"
MP3_PATH = HERE / "shibuya-voltage.mp3"
ANALYSIS_PATH = HERE / "analysis.json"

BAR = 480
BEAT = 120
TOTAL_BARS = 36
BPM = 136.0

rng = random.Random(20261208)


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


def generate_minimal_samples() -> float:
    """Synthesize clean punchy minimal 909 kit, tight sub-rumble & 4-bar sweep."""
    sr = 44100
    srng = random.Random(136138)

    # 1. Clean Punchy Minimal 909 Kick (230 ms): 175 -> 45 Hz, smooth round drive
    kn = int(sr * 0.23)
    kick = []
    phase = 0.0
    for i in range(kn):
        t = i / sr
        freq = 45.0 + 130.0 * math.exp(-t * 40.0)
        phase += 2.0 * math.pi * freq / sr
        body = math.sin(phase) * math.exp(-t * 10.5)
        click = (srng.uniform(-1.0, 1.0) * 0.26 + math.sin(2.0 * math.pi * 2100.0 * t) * 0.22) * math.exp(-t * 220.0)
        fade = 1.0 if i < kn - 400 else (kn - i) / 400.0
        v = math.tanh((body * 1.02 + click) * 1.18) * 0.90 * fade
        kick.append((v, v))
    write_stereo_wav(SAMPLES_DIR / "tech_kick.wav", kick, sr)

    # 2. Tight Dark Sub Rumble (200 ms): filtered 46 Hz sub tail
    rmn = int(sr * 0.20)
    rumble = []
    lp1 = lp2 = 0.0
    ph = 0.0
    for i in range(rmn):
        t = i / sr
        ph += 2.0 * math.pi * 46.25 / sr
        noise = srng.uniform(-1.0, 1.0)
        lp1 = 0.95 * lp1 + 0.05 * noise
        lp2 = 0.93 * lp2 + 0.07 * lp1
        env = math.sin(min(1.0, t / 0.04) * math.pi * 0.5) * math.exp(-t * 12.0)
        fade = 1.0 if i < rmn - 350 else (rmn - i) / 350.0
        sub = (math.sin(ph) * 0.42 + lp2 * 1.45) * env * fade
        rumble.append((math.tanh(sub * 1.15) * 0.68, math.tanh(sub * 1.15) * 0.68))
    write_stereo_wav(SAMPLES_DIR / "tech_rumble.wav", rumble, sr)

    # 3. Crisp Minimal Clap (150 ms)
    cn = int(sr * 0.15)
    clap = []
    hp_l = hp_r = pl = pr = 0.0
    for i in range(cn):
        t = i / sr
        tap = sum(math.exp(-(t - ms) * 160.0) for ms in (0.0, 0.008, 0.016) if t >= ms)
        env = min(1.0, tap * 0.62 + math.exp(-t * 28.0) * 0.48)
        wl, wr = srng.uniform(-1.0, 1.0), srng.uniform(-1.0, 1.0)
        hp_l = 0.84 * (hp_l + wl - pl)
        hp_r = 0.84 * (hp_r + wr - pr)
        pl, pr = wl, wr
        fade = 1.0 if i < cn - 250 else (cn - i) / 250.0
        clap.append((hp_l * env * 0.70 * fade, hp_r * env * 0.70 * fade))
    write_stereo_wav(SAMPLES_DIR / "tech_clap.wav", clap, sr)

    # 4. Tight Minimal Snare (135 ms)
    sn = int(sr * 0.135)
    snare = []
    hp_l = hp_r = pl = pr = 0.0
    for i in range(sn):
        t = i / sr
        tone = math.sin(2.0 * math.pi * (205.0 * math.exp(-t * 9.0) + 120.0) * t) * math.exp(-t * 30.0)
        wl, wr = srng.uniform(-1.0, 1.0), srng.uniform(-1.0, 1.0)
        hp_l = 0.83 * (hp_l + wl - pl)
        hp_r = 0.83 * (hp_r + wr - pr)
        pl, pr = wl, wr
        env = math.exp(-t * 34.0)
        fade = 1.0 if i < sn - 220 else (sn - i) / 220.0
        snare.append(((tone * 0.55 + hp_l * env * 0.55) * fade, (tone * 0.55 + hp_r * env * 0.55) * fade))
    write_stereo_wav(SAMPLES_DIR / "tech_snare.wav", snare, sr)

    # 5. Hats & Minimal 909 Ride
    for fname, dur_s, decay_r, metallic in [
        ("tech_hat_closed.wav", 0.036, 125.0, False),
        ("tech_hat_open.wav", 0.145, 22.0, True),
        ("tech_ride.wav", 0.20, 15.0, True),
    ]:
        hn = int(sr * dur_s)
        out = []
        hp1 = hp2 = p1 = p2 = 0.0
        for i in range(hn):
            t = i / sr
            metal = 0.0
            if metallic:
                for f in (312.0, 467.0, 589.0, 811.0, 1140.0):
                    metal += math.sin(2.0 * math.pi * f * t) * 0.10
            wl = srng.uniform(-1.0, 1.0) + metal
            wr = srng.uniform(-1.0, 1.0) + metal
            hp1 = 0.68 * (hp1 + wl - p1)
            hp2 = 0.68 * (hp2 + wr - p2)
            p1, p2 = wl, wr
            fade = 1.0 if i < hn - 200 else (hn - i) / 200.0
            env = math.exp(-t * decay_r) * fade * 0.52
            out.append((hp1 * env, hp2 * env))
        write_stereo_wav(SAMPLES_DIR / fname, out, sr)

    # 6. 4-bar Subtle Filtered Sweep Riser (bars 18..21 at 136 BPM)
    riser_sec = 4.0 * 4.0 * 60.0 / BPM
    rn = int(sr * riser_sec)
    riser = []
    lp_l = lp_r = 0.0
    for i in range(rn):
        frac = i / max(1, rn - 1)
        cutoff = 0.03 + 0.50 * (frac ** 2.2)
        wl, wr = srng.uniform(-1.0, 1.0), srng.uniform(-1.0, 1.0)
        lp_l += cutoff * (wl - lp_l)
        lp_r += cutoff * (wr - lp_r)
        amp = 0.04 + 0.34 * (frac ** 2.0)
        if i > rn - 500:
            amp *= max(0.0, (rn - i) / 500.0)
        riser.append((lp_l * amp, lp_r * amp))
    riser_path = SAMPLES_DIR / "tech_riser.wav"
    write_stereo_wav(riser_path, riser, sr)
    return ffprobe_duration(riser_path)


def build_base_project(riser_dur: float) -> dict:
    # Pitch map: 35=Rumble, 36=Kick, 38=Snare, 39=Clap, 42=ClosedHat, 46=OpenHat, 51=Ride
    drum_notes = []
    for b in range(TOTAL_BARS):
        off = b * BAR
        # Kick + tight off-beat rumble (intro 0..15, peak 22..35)
        if b < 16 or b >= 22:
            for beat in range(4):
                drum_notes.append(n(36, off + beat * 120, 95, jv(114, 3)))
                drum_notes.append(n(35, off + beat * 120 + 60, 75, jv(92 if b >= 22 else 78, 3)))
            if b >= 22 and b % 4 == 3:
                drum_notes.append(n(36, off + 420, 45, 88))

        # Crisp minimal hats (closed 16ths + off-beat open hat)
        if 2 <= b < 16 or b >= 22:
            if b >= 4:
                for beat in range(4):
                    drum_notes.append(n(46, off + beat * 120 + 60, 75, jv(80 if b >= 22 else 68, 4)))
            for step in range(0, 480, 30):
                if step % 120 != 60 or b < 4:
                    vel = 58 if step % 60 == 0 else (38 if step % 120 == 30 else 30)
                    drum_notes.append(n(42, off + step, 22, jv(vel, 5)))

        # Minimal clap on 2 & 4 (bars 8..15, 22..31)
        if (8 <= b < 16) or (22 <= b < 32):
            drum_notes.append(n(39, off + 120, 85, jv(98, 3)))
            drum_notes.append(n(39, off + 360, 85, jv(102, 3)))

        # Minimal metallic ride on peak groove (bars 22..31)
        if 22 <= b < 32:
            for step in range(0, 480, 60):
                drum_notes.append(n(51, off + step, 50, jv(72 if step % 120 == 60 else 50, 4)))

        # Minimal buildup snare roll (bars 19..21)
        if b == 19:
            for beat in range(4):
                drum_notes.append(n(38, off + beat * 120, 55, 70 + beat * 5))
        elif b == 20:
            for step in range(0, 480, 60):
                drum_notes.append(n(38, off + step, 42, 82 + step // 24))
        elif b == 21:
            for step in range(0, 420, 30):
                drum_notes.append(n(38, off + step, 26, min(120, 86 + step // 10)))
            drum_notes.append(n(39, off + 360, 80, 114))
        elif 22 <= b < 32 and b % 4 == 3:
            drum_notes.extend([n(38, off + 210, 40, 74), n(38, off + 420, 40, 82)])

    # 1. Surge Rubber Bass: hypnotic minimal sub/mid bass rolling in F# minor (F#1/F#2)
    bass_notes = []
    for b in range(TOTAL_BARS):
        off = b * BAR
        if 16 <= b <= 21:
            continue
        if b < 8:
            # Sparse rolling off-beat pulse
            for t in (60, 180, 300, 420):
                bass_notes.append(n(42, off + t, 48, jv(90, 4)))
        else:
            # Hypnotic syncopated 3-over-4 rolling bass pattern (F#2=42, A2=45, E2=40, C#3=49)
            seq = [
                (60, 42, 48, 98), (150, 42, 35, 82), (180, 42, 48, 96),
                (300, 45 if b % 2 == 1 else 42, 48, 102), (390, 40, 35, 86), (420, 42, 48, 100),
            ]
            if b % 4 == 3:
                seq[-1] = (420, 49, 48, 104)
            for t, p, d, v in seq:
                bass_notes.append(n(p, off + t, d, jv(v, 4)))

    # 2. Surge FM Pluck: hypnotic minimal motif connected in 4-note sentences with bar-4 breath rests
    # Recurring 4-note cell: F#4(66) -> C#5(73) -> A4(69) -> G#4(68)/E4(64)
    pluck_notes = []
    for b in range(TOTAL_BARS):
        off = b * BAR
        if 8 <= b <= 15:
            m = b % 4
            if m == 0:
                seq = [(60, 66, 70, 98), (120, 73, 70, 106), (180, 69, 95, 100), (270, 68, 95, 96)]
            elif m == 1:
                seq = [(60, 64, 70, 96), (120, 66, 85, 102), (240, 69, 120, 98)]
            elif m == 2:
                seq = [(60, 66, 70, 100), (120, 73, 70, 108), (180, 74, 95, 110), (270, 73, 100, 104)]
            else:
                seq = [(60, 73, 140, 102)]  # long breathing space >= 300 ticks!
            for t, p, d, v in seq:
                pluck_notes.append(n(p, off + t, d, jv(v, 3)))
        elif 16 <= b <= 21:
            if b in (16, 18, 20):
                pluck_notes.extend([n(66, off + 60, 75, 94), n(73, off + 150, 75, 100), n(69, off + 240, 95, 96), n(64, off + 330, 90, 92)])
        elif 22 <= b <= 31:
            m = (b - 22) % 4
            if m == 0:
                seq = [(60, 66, 70, 106), (120, 73, 70, 112), (180, 69, 75, 106), (270, 76, 95, 110)]
            elif m == 1:
                seq = [(60, 73, 75, 106), (150, 69, 75, 102), (240, 64, 110, 98)]
            elif m == 2:
                seq = [(60, 66, 70, 108), (120, 73, 70, 114), (180, 78, 85, 118), (270, 76, 95, 110)]
            else:
                seq = [(60, 73, 150, 106)]  # clean breath rest!
            for t, p, d, v in seq:
                pluck_notes.append(n(p, off + t, d, jv(v, 3)))
        elif b == 32:
            pluck_notes.append(n(66, off + 60, 160, 92))

    # 3. Surge Old Skool Detroit Minor Stab: sparse dub-techno chord echoing into space
    stab_notes = []
    # Hits cleanly on bar % 2 == 0 at beat 1.5 (tick 90) or beat 3.5 (tick 330)
    for b in range(4, TOTAL_BARS):
        off = b * BAR
        chord = [54, 57, 61, 64] if b % 8 != 6 else [52, 55, 59, 62]  # F#m7 / Em7
        if b < 16 and b % 2 == 0:
            for p in chord:
                stab_notes.append(n(p, off + 90, 70, 88 if b < 8 else 96))
        elif 16 <= b <= 21 and b % 2 == 0:
            for p in chord:
                stab_notes.append(n(p, off + 90, 90, 96))
        elif 22 <= b <= 31 and b % 2 == 0:
            for p in chord:
                stab_notes.append(n(p, off + 90, 75, 102))
            if b % 4 == 2:
                for p in chord:
                    stab_notes.append(n(p, off + 330, 65, 86))
        elif b == 34:
            for p in chord:
                stab_notes.append(n(p, off + 90, 110, 88))

    riser_start_sec = round(18.0 * 4.0 * 60.0 / BPM, 4)

    patterns = [
        {"type": "piano_roll", "id": "p_drums", "name": "Minimal 909 Kit", "bars": TOTAL_BARS, "ticks_per_bar": BAR, "notes": drum_notes, "legato": False, "swing": 0.0, "pitch_bends": [], "cc_events": []},
        {"type": "piano_roll", "id": "p_bass", "name": "Surge Rubber Bass", "bars": TOTAL_BARS, "ticks_per_bar": BAR, "notes": bass_notes, "legato": False, "swing": 0.0, "pitch_bends": [], "cc_events": []},
        {"type": "piano_roll", "id": "p_pluck", "name": "Surge FM Pluck", "bars": TOTAL_BARS, "ticks_per_bar": BAR, "notes": pluck_notes, "legato": False, "swing": 0.0, "pitch_bends": [], "cc_events": []},
        {"type": "piano_roll", "id": "p_stabs", "name": "Detroit Minor Dub Stabs", "bars": TOTAL_BARS, "ticks_per_bar": BAR, "notes": stab_notes, "legato": False, "swing": 0.0, "pitch_bends": [], "cc_events": []},
    ]

    tracks = [
        {
            "id": "tech_drums",
            "name": "Minimal 909 Kit",
            "type": "drum",
            "instrument": {
                "type": "sampler",
                "pads": [
                    {"pitch": 35, "path": "samples/tech_rumble.wav", "gain": 0.84},
                    {"pitch": 36, "path": "samples/tech_kick.wav", "gain": 1.0},
                    {"pitch": 38, "path": "samples/tech_snare.wav", "gain": 0.80},
                    {"pitch": 39, "path": "samples/tech_clap.wav", "gain": 0.86},
                    {"pitch": 42, "path": "samples/tech_hat_closed.wav", "gain": 0.56},
                    {"pitch": 46, "path": "samples/tech_hat_open.wav", "gain": 0.68},
                    {"pitch": 51, "path": "samples/tech_ride.wav", "gain": 0.60},
                ],
            },
            "volume": 0.48,
            "pan": 0.0,
            "muted": False,
            "patterns": ["p_drums"],
            "effects": fx(reverb=0.12, drive=0.06, eq_low_gain=1.0, comp_threshold=-15.0, comp_ratio=3.0),
            "modulators": [],
        },
        {
            "id": "riser_fx",
            "name": "Minimal Sweep Riser",
            "type": "audio",
            "instrument": {"type": "audio_file", "path": ""},
            "volume": 0.36,
            "pan": 0.0,
            "muted": False,
            "patterns": [],
            "effects": fx(reverb=0.28, send_delay=0.24, eq_low_gain=-6.0),
            "modulators": [],
        },
    ]

    arrangement = [
        {"track": "tech_drums", "pattern": "p_drums", "bar": 0, "len_bars": TOTAL_BARS},
    ]

    return {
        "version": "0.1",
        "project": {
            "name": "Shibuya Voltage",
            "bpm": BPM,
            "time_signature": [4, 4],
            "key": "F#",
            "scale": "minor",
            "swing": 0.0,
            "metronome": False,
            "humanize": 0.03,
            "timing": 0.01,
        },
        "tracks": tracks,
        "patterns": patterns,
        "arrangement": arrangement,
        "audio_clips": [
            {
                "track": "riser_fx",
                "path": "samples/tech_riser.wav",
                "start_sec": riser_start_sec,
                "offset_sec": 0.0,
                "len_sec": round(riser_dur, 4),
                "gain": 1.0,
            }
        ],
        "returns": {
            "reverb": {"gain": 0.90, "room_size": 0.70, "damping": 0.48, "width": 1.0, "low_cut_hz": 220.0, "high_cut_hz": 9000.0},
            "delay": {"gain": 0.72, "time_ms": 330, "feedback": 0.40, "sync": "eighth_dotted", "mode": "ping_pong", "low_cut_hz": 280.0, "high_cut_hz": 6800.0},
        },
        "tempo_changes": [
            {"tick": 0, "bpm": BPM},
            {"tick": 20 * BAR, "bpm": 138.0, "ramp": True},
        ],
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
            "Surge Rubber Bass",
            "/usr/share/surge-xt/patches_factory/Basses/Rubber Bass.fxp",
            {"amp_decay": "190 ms", "amp_release": "75 ms"},
            2,
            "note",
        ),
        (
            "Surge FM Pluck",
            "/usr/share/surge-xt/patches_factory/Plucks/FM Pluck.fxp",
            {"amp_decay": "220 ms", "amp_release": "140 ms"},
            4,
            "line",
        ),
        (
            "Detroit Minor Dub Stabs",
            "/usr/share/surge-xt/patches_3rdparty/Rozzer/Chords/Old Skool Detroit Minor Stab.fxp",
            {"amp_decay": "240 ms", "amp_release": "200 ms"},
            4,
            "chord",
        ),
    ]

    with McpClient(PROJECT_PATH) as mcp:
        for name, patch_path, target_controls, octave, aud_kind in specs:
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
            ("Surge FM Pluck", "com.elephantdsp.roomreverb"),
            ("Detroit Minor Dub Stabs", "com.auburnsounds.Selene"),
        ]:
            m_tid = re.search(rf"\b([a-zA-Z0-9_]+)\s+[\"']?{re.escape(tname)}", summary_final)
            if m_tid:
                tid = m_tid.group(1)
                fx_res = mcp.call("add_clap_fx", {"track_id": tid, "plugin_id": plugin_id})
                design_log["clap_fx"].append({"track": tid, "plugin_id": plugin_id, "result": fx_res.strip().splitlines()[0]})

    return design_log


def finalize_arrangement_and_mix() -> None:
    proj = json.loads(PROJECT_PATH.read_text())
    proj["patterns"] = [p for p in proj["patterns"] if not p["id"].endswith("_phrase") and p["id"] not in ("p1", "p2", "p3")]
    proj["arrangement"] = [a for a in proj["arrangement"] if not a["pattern"].endswith("_phrase")]

    specs = {
        "Surge Rubber Bass": {
            "id": "rubber_bass", "pattern": "p_bass", "volume": 0.48, "pan": -0.08,
            "effects": fx(reverb=0.06, send_delay=0.08, cutoff=0.76, eq_low_gain=-3.5, eq_mid_gain=1.0, eq_mid_freq=900.0, comp_threshold=-18.0, comp_ratio=2.8),
            "modulators": [
                {"dest": "cutoff", "shape": "sine", "rate_hz": 0.16, "depth": 0.24, "phase": 0.0},
            ],
        },
        "Surge FM Pluck": {
            "id": "fm_pluck", "pattern": "p_pluck", "volume": 1.65, "pan": -0.22,
            "effects": fx(reverb=0.28, send_delay=0.38, cutoff=0.86, eq_low_gain=-6.0, eq_mid_gain=1.0, eq_mid_freq=1800.0, eq_high_gain=0.0, comp_threshold=-20.0, comp_ratio=2.4),
            "modulators": [],
            "volume_automation": [
                {"tick": 8 * BAR, "gain": 1.55},
                {"tick": 16 * BAR, "gain": 1.35},
                {"tick": 22 * BAR, "gain": 1.75},
                {"tick": 32 * BAR, "gain": 1.25},
            ],
        },
        "Detroit Minor Dub Stabs": {
            "id": "detroit_stab", "pattern": "p_stabs", "volume": 1.15, "pan": 0.36,
            "effects": fx(reverb=0.34, send_delay=0.46, cutoff=0.84, eq_low_gain=-5.5, eq_mid_gain=-1.0, eq_mid_freq=850.0, eq_high_gain=-1.0),
            "modulators": [],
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
    riser_dur = generate_minimal_samples()
    base = build_base_project(riser_dur)
    PROJECT_PATH.write_text(json.dumps(base, indent=2) + "\n")

    design_log = design_surge_tracks_via_mcp()
    finalize_arrangement_and_mix()

    dur = render_mp3(PROJECT_PATH, MP3_PATH)
    report = verify_project(PROJECT_PATH, lead_track_id="fm_pluck", check_tracks_span=(0, 32))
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
