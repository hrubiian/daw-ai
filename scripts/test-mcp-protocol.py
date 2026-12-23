#!/usr/bin/env python3
"""MCP wire regression; run after cargo build -p daw-mcp. No audio device needed."""
from contextlib import contextmanager
import base64
import io
import json
import os
from pathlib import Path
import select
import struct
from socketserver import StreamRequestHandler, UnixStreamServer
import subprocess
import tempfile
from threading import Thread
import wave

ROOT = Path(__file__).resolve().parents[1]
BINARY = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")) / "debug/daw-mcp"
DEMO = ROOT / "examples/quickstart.daw.json"


@contextmanager
def mcp(arg, env=None):
    argv = [str(BINARY)] + ([str(a) for a in arg] if isinstance(arg, (list, tuple)) else [str(arg)])
    process = subprocess.Popen(argv, stdin=subprocess.PIPE,
                               stdout=subprocess.PIPE, text=True, env=env)
    def send(message):
        process.stdin.write(json.dumps(message) + "\n")
        process.stdin.flush()
    def rpc(identifier, method, params):
        send(dict(jsonrpc="2.0", id=identifier, method=method, params=params))
        # Bound a broken server response without requiring third-party packages.
        assert select.select([process.stdout], [], [], 10)[0], "MCP response timed out"
        response = json.loads(process.stdout.readline())
        assert response.get("id") == identifier, response
        return response
    try:
        response = rpc(1, "initialize", dict(protocolVersion="2024-11-05", capabilities={}, clientInfo=dict(name="regression", version="1")))
        assert "result" in response, response
        send(dict(jsonrpc="2.0", method="notifications/initialized"))
        yield rpc
    finally:
        process.stdin.close()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


# Exercise composition through the real stdio server, including file guards.
with tempfile.TemporaryDirectory(prefix="daw-mcp-compose-") as directory:
    path = Path(directory) / "song.daw.json"
    with mcp(path) as rpc:
        def compose_call(identifier, reject=False, **args):
            result = rpc(identifier, "tools/call", dict(name="compose", arguments=args))["result"]
            assert bool(result.get("isError")) == reject, result
            if not reject:
                return json.loads(result["content"][0]["text"])

        drums = dict(track="t1", mini="bd*4, ~ sd ~ sd, hh*8", replace=True)
        bass = dict(track="t2", root="A", scale="minor", rhythm="1..13..15..13..1",
                    humanize=0.12, follow="kick", replace=True)
        section = dict(bars=[1, 8], parts=[drums, bass])
        plan = compose_call(2, **section, preview=True)
        assert plan["status"] == "preview" and not path.exists()
        assert [p["notes"] for p in plan["parts"]] == [112, 64]
        compose_call(3, reject=True, bars=[1, 8], parts=[drums, dict(bass, rhythm="?")])
        assert not path.exists()
        saved = compose_call(4, **section, expected_hash=plan["hash"])
        assert saved["status"] == "saved" and saved["parts"] == plan["parts"]
        before = path.read_bytes()
        compose_call(5, reject=True, **section, expected_hash=plan["hash"])
        compose_call(6, reject=True, bars=[1, 8], parts=[dict(drums, replace=False)])
        compose_call(7, reject=True, bars=[1, 8], parts=[dict(drums, mini="sd"), dict(bass, rhythm="?")])
        assert before == path.read_bytes()
        after = compose_call(8, **section, expected_hash=saved["hash"])
        assert before == path.read_bytes() and saved["hash"] == after["hash"]
        assert not list(Path(directory).glob("*.py"))
        print("MCP compose preview, commit, rollback, collision, guard and deterministic retry passed")


with tempfile.TemporaryDirectory(prefix="daw-mcp-protocol-") as directory:
    with mcp(Path(directory) / "song.daw.json") as rpc:
        response = rpc(2, "tools/list", {})
        names = {tool["name"] for tool in response["result"]["tools"]}
        assert {"compose", "inspect_context", "edit_batch", "session_state", "session_command", "start_listen", "cancel_job", "job_status", "listen_section", "rate_render", "compare_renders", "render_history", "listening_feedback", "create_variation", "list_variations", "discard_variation", "transform_phrase", "set_sampler_variants", "apply_spatial_preset", "rescan_clap_plugins", "get_clap_params", "audition_excerpt", "prepare_audition", "record_audition_choice", "composition_guide", "analyze_melody", "set_volume_automation", "set_pattern_cc", "set_clip_gain"} <= names, names
        # G1: composition_guide keeps zero-arg compatibility and supports individually retrievable task sections.
        full_guide = rpc(201, "tools/call", dict(name="composition_guide", arguments={}))["result"]
        assert not full_guide.get("isError") and "Two-Stave Gate" in full_guide["content"][0]["text"], full_guide
        groove_guide = rpc(202, "tools/call", dict(name="composition_guide", arguments={"section": "groove"}))["result"]
        assert not groove_guide.get("isError") and "compare_groove" in groove_guide["content"][0]["text"], groove_guide
        # G4 + H1 + H2 wire test: feedback pagination, immutable drafts, transform_phrase, discard leaves file bytes untouched!
        fb_empty = json.loads(rpc(203, "tools/call", dict(name="listening_feedback", arguments={}))["result"]["content"][0]["text"])
        assert fb_empty["total_matched"] == 0 and fb_empty["entries"] == [], fb_empty
        song_file = Path(directory) / "song.daw.json"
        rpc(204, "tools/call", dict(name="set_tempo", arguments=dict(bpm=120)))
        before_bytes = song_file.read_bytes()
        v1 = json.loads(rpc(205, "tools/call", dict(name="create_variation", arguments=dict(
            id="v_melodic", label="More melodic", prompt="Lift melody",
            track_ids=["t2"], start_bar=0, end_bar=1, protected_track_ids=["t1"],
        )))["result"]["content"][0]["text"])
        v2 = json.loads(rpc(206, "tools/call", dict(name="create_variation", arguments=dict(
            id="v_space", label="More space", prompt="Leave rests",
            track_ids=["t2"], start_bar=0, end_bar=1, protected_track_ids=["t1"],
        )))["result"]["content"][0]["text"])
        assert v1["base_hash"] == v2["base_hash"] and v1["stale"] is False
        assert song_file.read_bytes() == before_bytes, "create_variation must not touch saved file"
        tr1 = json.loads(rpc(207, "tools/call", dict(name="transform_phrase", arguments=dict(
            variation_id="v_melodic", track_id="t2", transform=dict(op="transpose", semitones=3),
        )))["result"]["content"][0]["text"])
        assert tr1["draft_hash"] != tr1["base_hash"] and tr1["isolated_pattern_id"] != "p2", tr1
        assert song_file.read_bytes() == before_bytes, "transform_phrase must not touch saved file"
        disc = json.loads(rpc(208, "tools/call", dict(name="discard_variation", arguments=dict(id="v_space")))["result"]["content"][0]["text"])
        assert disc["status"] == "discarded"
        assert song_file.read_bytes() == before_bytes, "discard_variation must not touch saved file"
        listed = json.loads(rpc(209, "tools/call", dict(name="list_variations", arguments={}))["result"]["content"][0]["text"])
        assert [v["variation_id"] for v in listed["variations"]] == ["v_melodic"]
        # Editing the real song marks the existing variation stale and blocks further transforms on it.
        rpc(210, "tools/call", dict(name="set_tempo", arguments=dict(bpm=124)))
        stale_tr = rpc(211, "tools/call", dict(name="transform_phrase", arguments=dict(
            variation_id="v_melodic", track_id="t2", transform=dict(op="transpose", semitones=1),
        )))["result"]
        assert stale_tr["isError"] and "stale" in stale_tr["content"][0]["text"], stale_tr
        rpc(212, "tools/call", dict(name="discard_variation", arguments=dict(id="v_melodic")))
        assert len(groove_guide["content"][0]["text"]) < len(full_guide["content"][0]["text"])
        bad_guide = rpc(203, "tools/call", dict(name="composition_guide", arguments={"section": "bogus"}))["result"]
        assert bad_guide.get("isError"), bad_guide
        # C4: offline inspect_context returns compact structured JSON <= 4 KiB.
        ctx_res = rpc(204, "tools/call", dict(name="inspect_context", arguments={"track_limit": 8}))["result"]
        assert not ctx_res.get("isError"), ctx_res
        ctx_raw = ctx_res["content"][0]["text"]
        assert len(ctx_raw.encode()) <= 4096, len(ctx_raw.encode())
        ctx_obj = json.loads(ctx_raw)
        assert ctx_obj["mode"] == "offline" and ctx_obj["timing"]["ticks_per_quarter"] == 120, ctx_obj
        response = rpc(3, "tools/call", dict(name="project_summary", arguments={}))
        assert not response["result"].get("isError"), response
        response = rpc(4, "tools/call", dict(name="session_state", arguments={}))
        assert response["result"].get("isError"), response
        response = rpc(5, "tools/call", dict(name="render_history", arguments={}))
        assert not response["result"].get("isError"), response
        history = json.loads(response["result"]["content"][0]["text"])
        assert history == {"renders": [], "errors": [], "next_offset": None}, history
        response = rpc(6, "tools/call", dict(name="render_history", arguments={"limit": 101}))
        assert response["result"].get("isError"), response
        response = rpc(7, "tools/call", dict(name="job_status", arguments={"id": "../escape"}))
        assert response["result"].get("isError"), response
        response = rpc(8, "tools/call", dict(name="apply_spatial_preset", arguments={"preset": "tape_echo"}))
        assert not response["result"].get("isError"), response
        response = rpc(9, "tools/call", dict(name="get_project", arguments={}))
        project = json.loads(response["result"]["content"][0]["text"])
        assert project["returns"]["delay"]["sync"] == "eighth_dotted", project
        response = rpc(10, "tools/call", dict(name="set_returns", arguments={"params": {"delay": {"modulation_ms": 21}}}))
        assert response["result"].get("isError"), response
        response = rpc(11, "tools/call", dict(name="set_project", arguments={"json": DEMO.read_text()}))
        assert not response["result"].get("isError"), response
        comparison_args = {
            "reference": {"track_id": "drums", "pitch": 36},
            "target": {"track_id": "bass"},
            "start_bar": 0,
            "end_bar": 2,
        }
        response = rpc(12, "tools/call", dict(name="compare_groove", arguments=comparison_args))
        report = json.loads(response["result"]["content"][0]["text"])
        assert report["total"]["exact"] == 4 and report["total"]["target_onsets"] == 6, report
        assert report["bars"][0]["offsets"][2]["next_delta_ms"] < 0, report
        response = rpc(13, "tools/call", dict(name="analyze_melody", arguments={"track_id": "bass"}))
        assert not response["result"].get("isError"), response
        assert "melody (bass" in response["result"]["content"][0]["text"], response
        # A4: exact clip targeting preserves neighboring 8-bar clip and warns about shadowing,
        # while legacy covering mode keeps existing behavior.
        response = rpc(14, "tools/call", dict(name="place_clip", arguments={
            "track_id": "bass", "pattern_id": "bass_phrase", "bar": 2, "len_bars": 1,
            "offset_ticks": 120, "targeting": "exact",
        }))
        assert not response["result"].get("isError"), response
        place_text = response["result"]["content"][0]["text"]
        assert "bar 2+120t" in place_text and "shadowed" in place_text, place_text
        proj_after = json.loads(rpc(15, "tools/call", dict(name="get_project", arguments={}))["result"]["content"][0]["text"])
        bass_clips = [c for c in proj_after["arrangement"] if c["track"] == "bass"]
        assert any(c["bar"] == 0 and c.get("offset_ticks", 0) == 0 for c in bass_clips), bass_clips
        assert any(c["bar"] == 2 and c.get("offset_ticks", 0) == 120 for c in bass_clips), bass_clips
        response = rpc(16, "tools/call", dict(name="remove_clip", arguments={
            "track_id": "bass", "bar": 2, "offset_ticks": 120, "targeting": "exact",
        }))
        assert not response["result"].get("isError"), response
        proj_after_rm = json.loads(rpc(17, "tools/call", dict(name="get_project", arguments={}))["result"]["content"][0]["text"])
        bass_clips = [c for c in proj_after_rm["arrangement"] if c["track"] == "bass"]
        assert any(c["bar"] == 0 and c.get("offset_ticks", 0) == 0 for c in bass_clips), bass_clips
        assert not any(c["bar"] == 2 and c.get("offset_ticks", 0) == 120 for c in bass_clips), bass_clips
        print("MCP initialization, history, error handling, groove comparison, melody analysis and exact clip targeting: passed")


with tempfile.TemporaryDirectory(prefix="daw-mcp-track-check-") as directory:
    song = Path(directory) / "tracks.daw.json"
    project = json.loads(DEMO.read_text())
    project["project"]["bpm"] = 120
    project["patterns"] = []
    project["arrangement"] = []
    project["tracks"] = [
        dict(id=track_id, name=track_id, type="audio", muted=muted, volume=1, pan=0,
             patterns=[], instrument=dict(type="audio_file", path=audio))
        for track_id, audio, muted in [
            ("stereo", "transition.wav", False),
            ("missing", "missing.wav", False),
            ("muted", "transition.wav", True),
        ]
    ]
    song.write_text(json.dumps(project))
    with wave.open(str(song.with_name("transition.wav")), "wb") as source:
        source.setparams((2, 2, 8000, 0, "NONE", "not compressed"))
        source.writeframes(struct.pack("<hh", 8000, -8000) * 16000)
        source.writeframes(struct.pack("<hh", 2000, -2000) * 16000)
    before = song.read_bytes()
    with mcp(song) as rpc:
        result = rpc(2, "tools/call", dict(name="check_tracks", arguments={"end_bar": 2}))["result"]
        assert not result.get("isError"), result
        review = json.loads(result["content"][0]["text"])
        stereo, missing, muted = review["tracks"]
        assert [t["status"] for t in (stereo, missing, muted)] == ["audible", "render_error", "muted"], review
        bars = stereo["measurements"]["bars"]
        assert [bar["bar"] for bar in bars] == [0, 1], bars
        assert all(bar["has_clip"] and not bar["quiet"] for bar in bars), bars
        assert bars[1]["change_from_previous_db"] < -10, bars
        assert stereo["measurements"]["stereo_correlation"] < -.99, stereo

        args = dict(track_id="muted", start_bar=1, duration_seconds=.25)
        result = rpc(3, "tools/call", dict(name="listen_track", arguments=args))["result"]
        assert not result.get("isError"), result
        text, audio = result["content"]
        audition = json.loads(text["text"])
        assert audition["project_hash"] == review["project_hash"], audition
        track = audition["tracks"][0]
        assert track["saved_muted"] and track["status"] == "audible", track
        assert track["measurements"]["bars"][0]["bar"] == 1, track
        assert audio["type"] == "audio" and audio["mimeType"] == "audio/wav", audio.keys()
        with wave.open(io.BytesIO(base64.b64decode(audio["data"])), "rb") as wav:
            assert (wav.getnchannels(), wav.getsampwidth(), wav.getnframes()) == (2, 2, 11025)
            left, right = struct.unpack("<hh", wav.readframes(1))
            assert left > 1000 and right < -1000, (left, right)
    assert song.read_bytes() == before
    assert not song.with_name("renders").exists()
    # B2: 120 -> 240 BPM at tick 1920 (bar 4), requesting 3 s from bar 4 yields 132,300 stereo frames.
    speedup_song = Path(directory) / "speedup.daw.json"
    sp = json.loads(DEMO.read_text())
    sp["project"]["bpm"] = 120
    sp["tempo_changes"] = [{"tick": 1920, "bpm": 240.0, "ramp": False}]
    sp["patterns"] = []
    sp["arrangement"] = []
    sp["tracks"] = [dict(id="bed", name="bed", type="audio", muted=False, volume=1, pan=0,
                         patterns=[], instrument=dict(type="audio_file", path="long.wav"))]
    speedup_song.write_text(json.dumps(sp))
    with wave.open(str(speedup_song.with_name("long.wav")), "wb") as source:
        source.setparams((2, 2, 44100, 0, "NONE", "not compressed"))
        source.writeframes(struct.pack("<hh", 4000, 4000) * (14 * 44100))
    with mcp(speedup_song) as rpc:
        res = rpc(2, "tools/call", dict(name="listen_track", arguments=dict(track_id="bed", start_bar=4, duration_seconds=3.0)))["result"]
        assert not res.get("isError"), res
        meta = json.loads(res["content"][0]["text"])
        assert meta["start_bar"] == 4 and meta["end_bar"] == 7 and meta["truncated"] is False, meta
        with wave.open(io.BytesIO(base64.b64decode(res["content"][1]["data"])), "rb") as wav:
            assert (wav.getnchannels(), wav.getframerate(), wav.getnframes()) == (2, 44100, 132300)
    # B3 + B4: opposite-polarity stereo 440 Hz tone (peak 8192) -> ~-15.06 dBFS,
    # mono cancellation warning, mono excerpt peak 0, opt-in stereo excerpt peak 8192.
    import math, time
    stereo_song = Path(directory) / "wide.daw.json"
    ws = json.loads(DEMO.read_text())
    ws["project"]["bpm"] = 120
    ws["patterns"] = []
    ws["arrangement"] = []
    ws["tracks"] = [dict(id="wide", name="Wide", type="audio", muted=False, volume=1, pan=0,
                         patterns=[], instrument=dict(type="audio_file", path="side.wav"))]
    stereo_song.write_text(json.dumps(ws))
    with wave.open(str(stereo_song.with_name("side.wav")), "wb") as out:
        out.setparams((2, 2, 44100, 0, "NONE", "not compressed"))
        sig = (round(8192 * math.sin(2 * math.pi * 440 * i / 44100)) for i in range(4 * 44100))
        out.writeframes(b"".join(struct.pack("<hh", x, -x) for x in sig))
    with mcp(stereo_song, env=dict(os.environ, DAW_SF2=str((ROOT / "assets/GeneralUser.sf2").resolve()))) as rpc:
        mix = rpc(2, "tools/call", dict(name="analyze_mix", arguments=dict(start_bar=0, end_bar=2, lead_track_id="wide")))["result"]
        assert not mix.get("isError"), mix
        mix_text = mix["content"][0]["text"]
        assert "-15.1 dBFS" in mix_text or "-15.0 dBFS" in mix_text, mix_text
        assert "mono cancellation" in mix_text and "low-mid" in mix_text, mix_text
        # E4: three repeated metrics_only listens write 0 WAV bytes and create no renders/ directory.
        renders_dir = stereo_song.parent / "renders"
        pre_wavs = set(renders_dir.rglob("*.wav")) if renders_dir.exists() else set()
        for idx in range(3):
            ml = rpc(20 + idx, "tools/call", dict(name="listen", arguments=dict(start_bar=0, end_bar=2, metrics_only=True)))["result"]
            assert not ml.get("isError"), ml
            assert not ml["content"][0]["text"].startswith("render:"), ml
        post_wavs = set(renders_dir.rglob("*.wav")) if renders_dir.exists() else set()
        assert pre_wavs == post_wavs, f"metrics_only wrote WAV files: {post_wavs - pre_wavs}"
        job = rpc(3, "tools/call", dict(name="start_listen", arguments=dict(start_bar=0, end_bar=2)))["result"]["content"][0]["text"]
        for _ in range(100):
            st = json.loads(rpc(4, "tools/call", dict(name="job_status", arguments=dict(id=job)))["result"]["content"][0]["text"])
            if st["state"] == "completed":
                break
            assert st["state"] == "running", st
            time.sleep(0.05)
        mono_ex = rpc(5, "tools/call", dict(name="audition_excerpt", arguments=dict(id=job, offset_seconds=0, duration_seconds=1.0)))["result"]
        with wave.open(io.BytesIO(base64.b64decode(mono_ex["content"][1]["data"])), "rb") as wav:
            raw = wav.readframes(wav.getnframes())
            assert wav.getnchannels() == 1 and max(abs(x) for x, in struct.iter_unpack("<h", raw)) == 0
        stereo_ex = rpc(6, "tools/call", dict(name="audition_excerpt", arguments=dict(id=job, offset_seconds=0, duration_seconds=1.0, stereo=True)))["result"]
        with wave.open(io.BytesIO(base64.b64decode(stereo_ex["content"][1]["data"])), "rb") as wav:
            raw = wav.readframes(wav.getnframes())
            assert wav.getnchannels() == 2 and max(abs(x) for x, in struct.iter_unpack("<h", raw)) == 8192
    print("MCP track checks, render isolation, stereo excerpt, B2 speedup frames, B3/B4 stereo evidence and saved mute state: passed")


class SessionFixture(StreamRequestHandler):
    def handle(self):
        line = self.rfile.readline()
        if not line:
            return  # Socket discovery probe (excluded from command counts).
        import copy
        self.server.request_bytes += len(line)
        request = json.loads(line)
        state = self.server.state
        command = request["command"]
        cmd_type = command["type"]
        edit_types = [e["type"] for e in command.get("edits", [])] if cmd_type in ("batch", "preview") else []
        self.server.commands.append((cmd_type, edit_types))

        def respond(payload):
            raw = (json.dumps(payload) + "\n").encode()
            self.server.response_bytes += len(raw)
            self.wfile.write(raw)

        def fail(code, message):
            return dict(state, operation_id=request["operation_id"], error=dict(code=code, message=message))

        op_id = request["operation_id"]
        canonical = json.dumps(request, sort_keys=True)
        if cmd_type not in ("inspect", "inspect_scope"):
            expected_gen = request.get("expected_document_generation")
            if expected_gen is not None and expected_gen != state.get("document_generation"):
                respond(fail("document_changed", "The open document changed; reinspect before editing."))
                return
        if op_id in self.server.completed:
            prev_req, prev_resp = self.server.completed[op_id]
            if prev_req == canonical:
                respond(prev_resp)
            else:
                respond(fail("operation_id_reused", "operation id was already used for another request"))
            return

        if cmd_type == "inspect":
            resp = dict(state, operation_id=op_id, error=None)
        elif cmd_type in ("batch", "preview"):
            if request.get("expected_revision") != state["revision"]:
                respond(fail("revision_conflict", "refresh the project before retrying; nothing changed"))
                return
            next_proj = copy.deepcopy(state["project"])
            for edit in command["edits"]:
                etype = edit["type"]
                if etype == "replace":
                    next_proj = edit["project"]
                elif etype == "tempo":
                    next_proj["project"]["bpm"] = edit["bpm"]
                elif etype == "track":
                    track = next((t for t in next_proj["tracks"] if t["id"] == edit["id"]), None)
                    if track is None:
                        respond(fail("invalid_edit", f"missing track {edit['id']}"))
                        return
                    if edit.get("volume") is not None:
                        track["volume"] = edit["volume"]
                    if edit.get("pan") is not None:
                        track["pan"] = edit["pan"]
                    if edit.get("muted") is not None:
                        track["muted"] = edit["muted"]
                elif etype == "add_piano_roll":
                    track = next((t for t in next_proj["tracks"] if t["id"] == edit["track_id"]), None)
                    if track is None:
                        respond(fail("invalid_edit", f"missing track {edit['track_id']}"))
                        return
                    track["patterns"].append(edit["pattern_id"])
                    next_proj["patterns"].append(dict(
                        id=edit["pattern_id"], kind="piano_roll", name=edit["name"],
                        bars=edit["bars"], ticks_per_bar=480, notes=edit["notes"],
                    ))
                elif etype == "set_notes":
                    pat = next((p for p in next_proj["patterns"] if p["id"] == edit["pattern_id"]), None)
                    if pat is None:
                        respond(fail("invalid_edit", f"no piano-roll pattern '{edit['pattern_id']}'"))
                        return
                    pat["notes"] = edit["notes"]
                elif etype == "place_clip":
                    next_proj["arrangement"].append(dict(
                        track=edit["track_id"], pattern=edit["pattern_id"], bar=edit["bar"],
                        offset_ticks=edit.get("offset_ticks", 0), len_bars=edit.get("len_bars"),
                        gain=edit.get("gain", 1.0),
                    ))
                elif etype == "remove_clip":
                    before_len = len(next_proj["arrangement"])
                    next_proj["arrangement"] = [
                        s for s in next_proj["arrangement"]
                        if not (s["track"] == edit["track_id"] and s["bar"] == edit["bar"] and s.get("offset_ticks", 0) == edit.get("offset_ticks", 0))
                    ]
                    if len(next_proj["arrangement"]) == before_len:
                        respond(fail("invalid_edit", f"no clip at {edit['track_id']}@{edit['bar']}"))
                        return
                else:
                    respond(fail("invalid_edit", f"unsupported fixture edit: {etype}"))
                    return
            if cmd_type == "preview":
                resp = dict(state, operation_id=op_id, preview=next_proj, error=None)
                self.server.completed[op_id] = (canonical, copy.deepcopy(resp))
            else:
                self.server.history.append(copy.deepcopy(state["project"]))
                state["project"] = next_proj
                state["revision"] += 1
                state["recent_edit"] = command.get("label", "batch")
                if not self.server.pending_mode:
                    state["applied_revision"] = state["revision"]
                    state["engine_status"] = "applied"
                else:
                    state["engine_status"] = "pending"
                resp = dict(state, operation_id=op_id, error=None)
                self.server.completed[op_id] = (canonical, copy.deepcopy(resp))
        elif cmd_type == "undo":
            if request.get("expected_revision") != state["revision"]:
                respond(fail("revision_conflict", "refresh the project before retrying; nothing changed"))
                return
            if not self.server.history:
                respond(fail("invalid_edit", "nothing to undo"))
                return
            state["project"] = self.server.history.pop()
            state["revision"] += 1
            state["recent_edit"] = "undo"
            if not self.server.pending_mode:
                state["applied_revision"] = state["revision"]
                state["engine_status"] = "applied"
            else:
                state["engine_status"] = "pending"
            resp = dict(state, operation_id=op_id, error=None)
            self.server.completed[op_id] = (canonical, copy.deepcopy(resp))
        elif cmd_type == "list_cues":
            resp = dict(state, operation_id=op_id, error=None, cues=self.server.cues)
        elif cmd_type == "claim_cue":
            claimed = None
            for entry in self.server.cues:
                if entry["status"] == "queued" and (command.get("cue_id") is None or entry["request"]["id"] == command.get("cue_id")):
                    entry["status"] = "claimed"
                    entry["claimed_by"] = command["client_id"]
                    claimed = entry["request"]
                    break
            resp = dict(state, operation_id=op_id, error=None, claimed_cue=claimed, cues=self.server.cues)
        elif cmd_type == "return_cue_draft":
            cue_id = command["cue_id"]
            entry = next((c for c in self.server.cues if c["request"]["id"] == cue_id), None)
            if entry is None:
                respond(fail("invalid_cue_draft", f"unknown cue '{cue_id}'"))
                return
            entry["status"] = "draft_ready"
            entry.setdefault("drafts", []).append(dict(
                reply_id=command["reply_id"], cue_id=cue_id, client_id=command["client_id"],
                actor=command["actor"], label=command["label"],
                base_revision=command["base_revision"], base_hash=command["base_hash"],
                edits=command["edits"], draft_project=state["project"], draft_hash=state["project_hash"],
                diff_summary=command.get("diff_summary", []), status="draft_ready",
            ))
            resp = dict(state, operation_id=op_id, error=None, cues=self.server.cues)
        elif cmd_type == "cancel_cue":
            cue_id = command["cue_id"]
            entry = next((c for c in self.server.cues if c["request"]["id"] == cue_id), None)
            if entry is None:
                respond(fail("invalid_cue", f"unknown cue '{cue_id}'"))
                return
            entry["status"] = "cancelled"
            resp = dict(state, operation_id=op_id, error=None, cues=self.server.cues)
        else:
            respond(fail("invalid_edit", f"unsupported fixture command: {cmd_type}"))
            return
        respond(resp)


@contextmanager
def live_session(sockets, name):
    project = json.loads(DEMO.read_text())
    project["project"]["name"] = name
    sock_path = sockets / f"{name}.sock"
    with UnixStreamServer(str(sock_path), SessionFixture) as server:
        server.socket_path = sock_path
        server.commands = []
        server.cues = []
        server.request_bytes = 0
        server.response_bytes = 0
        server.history = []
        server.completed = {}
        server.pending_mode = False
        server.state = dict(version=1, project=project, revision=0, project_hash="test",
                            recent_edit="opened", project_directory=str(sockets.parent),
                            document_generation=1,
                            engine_status="applied", applied_revision=0, playback_tick=0,
                            playing=False, error=None)
        worker = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True)
        worker.start()
        try:
            yield server
        finally:
            server.shutdown()
            worker.join()
    # Leave the closed socket in place to exercise stale-file discovery.


with tempfile.TemporaryDirectory(prefix="daw-mcp-live-") as directory:
    sockets = Path(directory) / f"daw-ai-{os.getuid()}"
    sockets.mkdir(mode=0o700)
    with mcp("--live", env=dict(os.environ, XDG_RUNTIME_DIR=directory)) as rpc:
        def call(identifier, name, **arguments):
            return rpc(identifier, "tools/call", dict(name=name, arguments=arguments))["result"]

        missing = call(2, "session_state")
        assert missing["isError"] and "No live DAW session" in missing["content"][0]["text"], missing
        assert not (Path(directory) / "live.daw.json").exists(), "no file fallback when disconnected"

        with live_session(sockets, "First") as first:
            state = json.loads(call(3, "session_state")["content"][0]["text"])
            assert state["project"]["project"]["name"] == "First" and state["document_generation"] == 1, state
            assert first.commands == [("inspect", [])], f"expected 1 inspect for session_state, got {first.commands}"

            # C3: automatic --live set_tempo must use <= 1 Inspect + 1 Batch with Edit::Tempo (no Replace, no reread).
            first.commands.clear()
            first.request_bytes = 0
            res = call(4, "set_tempo", bpm=112)
            assert not res.get("isError"), res
            assert "tempo set to 112" in res["content"][0]["text"], res
            assert "Session revision 1 · engine applied" in res["content"][0]["text"], res
            assert first.commands == [("inspect", []), ("batch", ["tempo"])], first.commands
            assert first.request_bytes < 1024, f"typed tempo request too large: {first.request_bytes} bytes"

            # C1 + C3: clamping preserves stored clamped BPM and uses Edit::Tempo.
            first.commands.clear()
            clamped = call(5, "set_tempo", bpm=999)
            assert not clamped.get("isError"), clamped
            assert clamped["content"][0]["text"].startswith("tempo set to 400\n"), clamped
            assert first.state["project"]["project"]["bpm"] == 400.0
            assert first.commands == [("inspect", []), ("batch", ["tempo"])], first.commands

            # C3: pending engine status is surfaced directly from commit response.
            first.pending_mode = True
            first.commands.clear()
            pending = call(6, "set_tempo", bpm=124)
            assert not pending.get("isError"), pending
            assert "Session revision 3 · engine pending" in pending["content"][0]["text"], pending
            assert first.commands == [("inspect", []), ("batch", ["tempo"])], first.commands
            first.pending_mode = False

            # C3: typed set_track (mix-only fields) and set_notes send typed deltas, no Replace, no reread.
            first.commands.clear()
            tr = call(7, "set_track", track_id="bass", volume=0.75, pan=-0.2)
            assert not tr.get("isError"), tr
            assert first.commands == [("inspect", []), ("batch", ["track"])], first.commands

            first.commands.clear()
            sn = call(8, "set_notes", pattern_id="bass_phrase", notes=[dict(pitch=48, tick=0, duration=120, vel=100)])
            assert not sn.get("isError"), sn
            assert first.commands == [("inspect", []), ("batch", ["set_notes"])], first.commands

            # C3: stale expected_revision, idempotent retry, reused op ID with different payload, and undo.
            stale = call(9, "session_command", json=json.dumps(dict(
                version=1, operation_id="op-stale", expected_revision=0,
                command=dict(type="batch", label="stale", edits=[dict(type="tempo", bpm=100)]),
            )))
            assert stale["isError"] and "revision_conflict" in stale["content"][0]["text"], stale

            cur_rev = first.state["revision"]
            idem_req = json.dumps(dict(
                version=1, operation_id="op-idem", expected_revision=cur_rev,
                command=dict(type="batch", label="idem", edits=[dict(type="tempo", bpm=118)]),
            ))
            ok1 = call(10, "session_command", json=idem_req)
            assert not ok1.get("isError"), ok1
            ok2 = call(11, "session_command", json=idem_req)
            assert not ok2.get("isError"), ok2
            assert json.loads(ok2["content"][0]["text"])["revision"] == cur_rev + 1
            assert first.state["revision"] == cur_rev + 1, "idempotent retry must not double-commit"

            reused = call(12, "session_command", json=json.dumps(dict(
                version=1, operation_id="op-idem", expected_revision=cur_rev,
                command=dict(type="batch", label="different", edits=[dict(type="tempo", bpm=119)]),
            )))
            assert reused["isError"] and "operation_id_reused" in reused["content"][0]["text"], reused

            undone = call(13, "session_command", json=json.dumps(dict(
                version=1, operation_id="op-undo", expected_revision=cur_rev + 1,
                command=dict(type="undo"),
            )))
            assert not undone.get("isError"), undone
            assert first.state["project"]["project"]["bpm"] == 124.0, first.state["project"]["project"]["bpm"]

            # C2: same-folder document switch (same socket AND same project_directory, bumped document_generation).
            first.state["project"]["project"]["name"] = "Second song in same folder"
            first.state["document_generation"] = 2
            blocked_same_dir = call(14, "set_tempo", bpm=115)
            assert blocked_same_dir["isError"] and "session changed" in blocked_same_dir["content"][0]["text"], blocked_same_dir
            assert first.state["project"]["project"]["bpm"] == 124.0, "rejected write must not modify new song"
            state = json.loads(call(15, "session_state")["content"][0]["text"])
            assert state["project"]["project"]["name"] == "Second song in same folder" and state["document_generation"] == 2
            # C4: live inspect_context uses 1 Inspect in automatic mode and returns live revision/doc metadata <= 4 KiB.
            first.commands.clear()
            live_ctx = call(150, "inspect_context", track_ids=["bass"])
            assert not live_ctx.get("isError"), live_ctx
            assert first.commands == [("inspect", [])], first.commands
            live_ctx_obj = json.loads(live_ctx["content"][0]["text"])
            assert live_ctx_obj["mode"] == "live" and live_ctx_obj["document"]["document_generation"] == 2, live_ctx_obj

            # C5: edit_batch preview + commit over wire without escaped JSON.
            cur_rev = live_ctx_obj["revision"]
            prev_batch = call(151, "edit_batch", label="Bass tweak", expected_revision=cur_rev,
                              operation_id="wire-prev-1", preview=True,
                              edits=[dict(type="tempo", bpm=115.0), dict(type="track", id="bass", volume=0.8)])
            assert not prev_batch.get("isError"), prev_batch
            assert json.loads(prev_batch["content"][0]["text"])["status"] == "previewed"
            assert first.state["revision"] == cur_rev
            commit_batch = call(152, "edit_batch", label="Bass tweak", expected_revision=cur_rev,
                                operation_id="wire-commit-1", preview=False,
                                edits=[dict(type="tempo", bpm=115.0), dict(type="track", id="bass", volume=0.8)])
            assert not commit_batch.get("isError"), commit_batch
            commit_obj = json.loads(commit_batch["content"][0]["text"])
            assert commit_obj["status"] == "committed" and commit_obj["revision"] == cur_rev + 1, commit_obj
            assert first.state["project"]["project"]["bpm"] == 115.0

            # G3: 4-call live inspect -> edit_batch -> pinned start_listen -> bounded job_status,
            # plus listen_section (audio + text-only clients) and edit during in-flight render.
            live_wav = Path(directory) / "live_tone.wav"
            with wave.open(str(live_wav), "wb") as out:
                out.setparams((2, 2, 44100, 0, "NONE", "not compressed"))
                out.writeframes(struct.pack("<hh", 6000, -6000) * (4 * 44100))
            first.state["project"]["project"]["bpm"] = 120.0
            first.state["project"]["patterns"] = []
            first.state["project"]["arrangement"] = []
            first.state["project"]["tracks"] = [dict(
                id="audio1", name="Audio1", type="audio", muted=False, volume=0.9, pan=0.0,
                patterns=[], instrument=dict(type="audio_file", path="live_tone.wav"),
            )]
            # Call 1: inspect_context
            g3_ctx = json.loads(call(160, "inspect_context")["content"][0]["text"])
            g3_rev = g3_ctx["revision"]
            g3_gen = g3_ctx["document"]["document_generation"]
            # Call 2: edit_batch
            g3_edit = json.loads(call(
                161, "edit_batch", label="G3 tempo", expected_revision=g3_rev,
                operation_id="g3-edit-1", preview=False,
                edits=[dict(type="tempo", bpm=120.0), dict(type="track", id="audio1", volume=0.8)],
            )["content"][0]["text"])
            assert g3_edit["status"] == "committed" and g3_edit["revision"] == g3_rev + 1, g3_edit
            new_rev = g3_edit["revision"]
            # Stale revision / wrong document generation rejected BEFORE queuing.
            bad_rev = call(162, "start_listen", start_bar=0, end_bar=1, expected_revision=g3_rev)
            assert bad_rev["isError"] and "revision_conflict" in bad_rev["content"][0]["text"], bad_rev
            bad_gen = call(163, "start_listen", start_bar=0, end_bar=1, expected_document_generation=g3_gen + 9)
            assert bad_gen["isError"] and "document_generation_conflict" in bad_gen["content"][0]["text"], bad_gen
            # Call 3: pinned start_listen
            g3_job = call(
                164, "start_listen", start_bar=0, end_bar=1,
                expected_revision=new_rev, expected_document_generation=g3_gen,
            )
            assert not g3_job.get("isError"), g3_job
            g3_job_id = g3_job["content"][0]["text"]
            # Apply another live edit while job may still be in flight; job keeps its pinned revision.
            concurrent_edit = json.loads(call(
                165, "edit_batch", label="Post-start edit", expected_revision=new_rev,
                operation_id="g3-edit-2", preview=False,
                edits=[dict(type="track", id="audio1", volume=0.7)],
            )["content"][0]["text"])
            assert concurrent_edit["revision"] == new_rev + 1
            # Call 4: bounded wait job_status (single call, no polling loop!).
            g3_status = json.loads(call(166, "job_status", id=g3_job_id, wait_seconds=10.0)["content"][0]["text"])
            assert g3_status["state"] == "completed", g3_status
            assert g3_status["session_revision"] == new_rev and g3_status["document_generation"] == g3_gen, g3_status
            # listen_section audio client: returns text JSON (no base64) + stereo WAV audio block.
            cur_after = concurrent_edit["revision"]
            ls_audio = call(
                167, "listen_section", start_bar=0, end_bar=1,
                expected_revision=cur_after, expected_document_generation=g3_gen,
                wait_seconds=10.0, include_audio=True, stereo=True, excerpt_duration_seconds=1.0,
            )
            assert not ls_audio.get("isError"), ls_audio
            assert len(ls_audio["content"]) == 2, ls_audio
            ls_meta_text = ls_audio["content"][0]["text"]
            assert "UklGR" not in ls_meta_text, "base64 WAV must not appear in text block"
            ls_meta = json.loads(ls_meta_text)
            assert ls_meta["state"] == "completed" and ls_meta["excerpt"]["included_audio"] is True, ls_meta
            assert ls_meta["session_revision"] == cur_after, ls_meta
            assert ls_audio["content"][1]["type"] == "audio"
            with wave.open(io.BytesIO(base64.b64decode(ls_audio["content"][1]["data"])), "rb") as wav:
                assert wav.getnchannels() == 2 and wav.getnframes() == 44100
            # listen_section text-only client: returns only 1 text block, no audio block.
            ls_text = call(
                168, "listen_section", start_bar=0, end_bar=1,
                expected_revision=cur_after, expected_document_generation=g3_gen,
                wait_seconds=10.0, include_audio=False,
            )
            assert not ls_text.get("isError"), ls_text
            assert len(ls_text["content"]) == 1, ls_text
            ls_text_meta = json.loads(ls_text["content"][0]["text"])
            assert ls_text_meta["state"] == "completed" and ls_text_meta["excerpt"]["included_audio"] is False, ls_text_meta

            # SR4: opt-in claim_cue / return_cue_draft / list_cues / cancel_cue over MCP wire.
            first.cues.append(dict(
                request=dict(
                    id="wire-cue-1", document_generation=g3_gen, base_revision=cur_after,
                    base_hash="fixture-hash", track_id="audio1", track_name="Audio1",
                    start_bar=0, end_bar=1, scope="this_occurrence", repeat_count=1,
                    guide_track_ids=[], protected_track_ids=[], comments_context=[],
                    prompt="tighter dynamics", created_epoch_ms=1000, timeout_ms=60000,
                ),
                status="queued", drafts=[],
            ))
            claimed = json.loads(call(169, "claim_cue", client_id="wire-bridge")["content"][0]["text"])
            assert claimed["claimed_cue"]["id"] == "wire-cue-1", claimed
            ret_cue = json.loads(call(
                170, "return_cue_draft", reply_id="wr-1", cue_id="wire-cue-1",
                client_id="wire-bridge", actor="player:Audio1 (ai)", label="Take 1",
                base_revision=cur_after, base_hash="fixture-hash",
                edits=[dict(type="track", id="audio1", volume=0.75)],
            )["content"][0]["text"])
            assert ret_cue["status"] == "returned", ret_cue
            listed_cues = json.loads(call(171, "list_cues")["content"][0]["text"])
            assert listed_cues["cues"][0]["status"] == "draft_ready", listed_cues
            cancelled_cue = json.loads(call(172, "cancel_cue", cue_id="wire-cue-1")["content"][0]["text"])
            assert cancelled_cue["status"] == "cancelled", cancelled_cue

            # Compact claims and replies omit unrelated queue entries and draft songs.
            first.cues.append(dict(
                request=dict(first.cues[0]["request"], id="wire-cue-2", track_id="t2",
                             track_name="Bass", prompt="Play the root"),
                status="queued", drafts=[],
            ))
            claim = json.loads(call(173, "claim_cue", client_id="wire-bridge", compact=True)["content"][0]["text"])
            assert "cues" not in claim and claim["claimed_cue"]["id"] == "wire-cue-2"
            returned = json.loads(call(
                174, "return_cue_draft", reply_id="wr-2", cue_id="wire-cue-2",
                client_id="wire-bridge", actor="player:bass", label="Root",
                base_revision=cur_after, base_hash="fixture-hash", part=dict(track="t2", rhythm="1..."),
            )["content"][0]["text"])
            assert returned["status"] == "returned" and "cues" not in returned
            assert first.cues[-1]["drafts"][0]["edits"][0]["type"] == "cue_part"

        # C2: disconnect after session exits — no file fallback!
        disconnected = call(17, "set_tempo", bpm=105)
        assert disconnected["isError"] and "No live DAW session" in disconnected["content"][0]["text"], disconnected
        assert not (Path(directory) / "live.daw.json").exists(), "must not fall back to files on disconnect"

        # C2: restart (new socket) requires reinspection before writing.
        with live_session(sockets, "Second") as second:
            edit = call(18, "set_tempo", bpm=99)
            assert edit["isError"] and "session changed" in edit["content"][0]["text"], edit
            state = json.loads(call(19, "session_state")["content"][0]["text"])
            assert state["project"]["project"]["name"] == "Second" and state["revision"] == 0, state
            assert not call(20, "set_tempo", bpm=106).get("isError")
            with live_session(sockets, "Third") as third:
                ambiguous = call(21, "session_state")
                assert ambiguous["isError"] and "Multiple live DAW sessions" in ambiguous["content"][0]["text"], ambiguous
                # C2: explicit --session selection works cleanly even when multiple sessions exist.
                with mcp(["--session", str(third.socket_path)], env=dict(os.environ, XDG_RUNTIME_DIR=directory)) as explicit_rpc:
                    def ecall(identifier, name, **arguments):
                        return explicit_rpc(identifier, "tools/call", dict(name=name, arguments=arguments))["result"]
                    es = json.loads(ecall(2, "session_state")["content"][0]["text"])
                    assert es["project"]["project"]["name"] == "Third", es
                    third.commands.clear()
                    et = ecall(3, "set_tempo", bpm=133)
                    assert not et.get("isError"), et
                    assert third.commands == [("inspect", []), ("batch", ["tempo"])], third.commands
                    # Same-folder document switch inside explicit --session blocks writes until reinspected.
                    third.state["document_generation"] = 2
                    eblocked = ecall(4, "set_tempo", bpm=140)
                    assert eblocked["isError"] and "session changed" in eblocked["content"][0]["text"], eblocked
                    assert not ecall(5, "project_summary").get("isError")
                    assert not ecall(6, "set_tempo", bpm=140).get("isError")
                # Disconnect on explicit --session never falls back to files.
            # Third is now closed; explicit --session on Second still works and Second still has bpm 106.
            state = json.loads(call(22, "session_state")["content"][0]["text"])
            assert state["project"]["project"]["bpm"] == 106, state
        print("MCP live C1/C2/C3 (typed tempo/track/notes, <=1 inspect + 1 batch, doc generation, restart, multi-session, explicit --session, disconnect): passed")

    # H3–H7 wire protocol test over stdio JSON-RPC (compare, blind/open diff, stale conflict,
    # rebuild + re-compare + checked accept + undo, durable versions, combine_variations).
    with tempfile.TemporaryDirectory(prefix="daw_h3_h7_wire_") as hdir:
        hroot = Path(hdir)
        tone = hroot / "tone.wav"
        with wave.open(str(tone), "wb") as out:
            out.setparams((1, 2, 44100, 0, "NONE", "not compressed"))
            out.writeframes(struct.pack("<h", 9000) * 2205)
        sf2 = hroot / "dummy.sf2"
        sf2.write_bytes(b"")
        hsong = hroot / "takes.daw.json"
        sampler = lambda p: dict(type="sampler", pads=[dict(pitch=p, path="tone.wav")])
        proj = dict(
            version="0.1",
            project=dict(name="WireTakes", bpm=120.0, time_signature=[4, 4], key="C", scale="major"),
            tracks=[
                dict(id="drums", name="Drums", type="drum", muted=False, volume=0.85, pan=0.0, patterns=["p_d"], instrument=sampler(36)),
                dict(id="bass", name="Bass", type="melodic", muted=False, volume=0.90, pan=0.0, patterns=["p_b"], instrument=sampler(40)),
                dict(id="chords", name="Chords", type="melodic", muted=False, volume=0.75, pan=0.0, patterns=["p_c"], instrument=sampler(60)),
            ],
            patterns=[
                dict(id="p_d", type="piano_roll", name="Drums", bars=4, ticks_per_bar=480, notes=[dict(pitch=36, tick=0, duration=120, vel=100)]),
                dict(id="p_b", type="piano_roll", name="Bass", bars=4, ticks_per_bar=480, notes=[
                    dict(pitch=40, tick=0, duration=240, vel=100),
                    dict(pitch=43, tick=480, duration=240, vel=95),
                ]),
                dict(id="p_c", type="piano_roll", name="Chords", bars=4, ticks_per_bar=480, notes=[dict(pitch=60, tick=0, duration=480, vel=85)]),
            ],
            arrangement=[
                dict(track="drums", pattern="p_d", bar=0, offset_ticks=0, len_bars=16, gain=1.0),
                dict(track="bass", pattern="p_b", bar=0, offset_ticks=0, len_bars=16, gain=1.0),
                dict(track="chords", pattern="p_c", bar=0, offset_ticks=0, len_bars=16, gain=1.0),
            ],
        )
        hsong.write_text(json.dumps(proj))
        with mcp(hsong, env=dict(os.environ, DAW_SF2=str(sf2))) as rpc:
            def hcall(rid, _tool, **arguments):
                return rpc(rid, "tools/call", dict(name=_tool, arguments=arguments))["result"]

            # Create two takes on bars 8..16, transform, diff (blind + open), compare (with reuse).
            va = json.loads(hcall(10, "create_variation", id="wa", label="Wire A", prompt="lift",
                                  track_ids=["bass"], start_bar=8, end_bar=16,
                                  protected_track_ids=["drums", "chords"])["content"][0]["text"])
            vb = json.loads(hcall(11, "create_variation", id="wb", label="Wire B", prompt="high",
                                  track_ids=["bass"], start_bar=8, end_bar=16,
                                  protected_track_ids=["drums", "chords"])["content"][0]["text"])
            ta = json.loads(hcall(12, "transform_phrase", variation_id="wa", track_id="bass",
                                  transform=dict(op="replace_notes", notes=[
                                      dict(pitch=45, tick=3 * 480 + 360, duration=360, vel=105)
                                  ]))["content"][0]["text"])
            tb = json.loads(hcall(13, "transform_phrase", variation_id="wb", track_id="bass",
                                  transform=dict(op="replace_notes", notes=[
                                      dict(pitch=50, tick=4 * 480 + 240, duration=240, vel=110)
                                  ]))["content"][0]["text"])

            # H4: blind vs unblinded diff_variation
            d_blind = json.loads(hcall(14, "diff_variation", variation_id="wa", blind=True)["content"][0]["text"])
            assert d_blind["blind"] is True and d_blind["differences_hidden"] is True and d_blind["changes"] == [], d_blind
            d_open = json.loads(hcall(15, "diff_variation", variation_id="wa", blind=False)["content"][0]["text"])
            assert d_open["blind"] is False and len(d_open["changes"]) > 0, d_open

            # H7: combine_variations (overlap rejected, valid 8..12 + 12..16 succeeds & keeps sources open)
            ov = hcall(16, "combine_variations", id="bad_ov", label="Overlap", slices=[
                dict(variation_id="wa", track_id="bass", start_bar=8, end_bar=13),
                dict(variation_id="wb", track_id="bass", start_bar=12, end_bar=16),
            ])
            assert ov["isError"] and "overlapping" in ov["content"][0]["text"], ov
            comb = json.loads(hcall(17, "combine_variations", id="wab", label="Wire Combined", slices=[
                dict(variation_id="wa", track_id="bass", start_bar=8, end_bar=12),
                dict(variation_id="wb", track_id="bass", start_bar=12, end_bar=16),
            ])["content"][0]["text"])
            assert comb["source_draft_ids"] == ["wa", "wb"] and comb["sources_preserved"] is True, comb

            # H3: compare_variations (first renders, second reuses)
            cmp1 = json.loads(hcall(18, "compare_variations", variation_ids=["wab"], tail_bars=0)["content"][0]["text"])
            assert cmp1["status"] == "complete", cmp1
            cmp2 = json.loads(hcall(19, "compare_variations", variation_ids=["wab"], tail_bars=0)["content"][0]["text"])
            assert cmp2["base"]["reused"] is True and cmp2["variations"][0]["reused"] is True, cmp2

            # H6: save_version, list_versions, preview_version (no mutation)
            sv = json.loads(hcall(20, "save_version", id="v1", name="Before accept")["content"][0]["text"])
            assert sv["id"] == "v1", sv
            lv = json.loads(hcall(21, "list_versions")["content"][0]["text"])
            assert len(lv["versions"]) == 1, lv
            pv = json.loads(hcall(22, "preview_version", id="v1")["content"][0]["text"])
            assert pv["song_modified"] is False, pv

            # H5: intervening drum edit makes wab stale -> rejected with conflict -> rebuild -> fresh compare -> accept!
            assert not hcall(23, "set_track", track_id="drums", volume=0.5).get("isError")
            stale = hcall(24, "apply_revision", variation_id="wab",
                          expected_base_hash=comb["base_hash"], expected_draft_hash=comb["draft_hash"],
                          operation_id="wire-op-stale")
            assert stale["isError"] and "stale_base" in stale["content"][0]["text"], stale
            reb = json.loads(hcall(25, "rebuild_variation", variation_id="wab")["content"][0]["text"])
            assert reb["status"] == "rebuilt" and reb["comparison_cleared"] is True, reb
            nocmp = hcall(26, "apply_revision", variation_id="wab",
                          expected_base_hash=reb["new_base_hash"], expected_draft_hash=reb["new_draft_hash"],
                          operation_id="wire-op-nocmp")
            assert nocmp["isError"] and "comparison_required" in nocmp["content"][0]["text"], nocmp
            cmp3 = json.loads(hcall(27, "compare_variations", variation_ids=["wab"], tail_bars=0)["content"][0]["text"])
            assert cmp3["status"] == "complete", cmp3
            acc = json.loads(hcall(28, "apply_revision", variation_id="wab",
                                   expected_base_hash=reb["new_base_hash"], expected_draft_hash=reb["new_draft_hash"],
                                   operation_id="wire-op-accept")["content"][0]["text"])
            assert acc["status"] == "applied", acc
            # Idempotent retry + reused op_id with different payload rejection
            acc_rep = json.loads(hcall(29, "apply_revision", variation_id="wab",
                                       expected_base_hash=reb["new_base_hash"], expected_draft_hash=reb["new_draft_hash"],
                                       operation_id="wire-op-accept")["content"][0]["text"])
            assert acc_rep["status"] == "applied", acc_rep
            reused = hcall(30, "apply_revision", variation_id="wa",
                           expected_base_hash=va["base_hash"], expected_draft_hash=ta["draft_hash"],
                           operation_id="wire-op-accept")
            assert reused["isError"] and "operation_id_reused" in reused["content"][0]["text"], reused
            # H6: restore v1 via checked restore_version
            restored = json.loads(hcall(31, "restore_version", id="v1",
                                        expected_base_hash=acc["project_hash"],
                                        operation_id="wire-op-restore")["content"][0]["text"])
            assert restored["status"] == "applied" and restored["restored_version_id"] == "v1", restored
        print("MCP H3-H7 wire (compare/reuse, blind/open diff, stale conflict/rebuild/accept/idempotency, durable versions, combine_variations): passed")
