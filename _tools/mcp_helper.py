"""Shared MCP client, headless MP3 renderer, and daw-mcp verification helper."""

from __future__ import annotations

import json
import os
import re
import select
import subprocess
import time
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
DAW_MCP_BIN = REPO_ROOT / "target" / "debug" / "daw-mcp"
DAW_AI_BIN = REPO_ROOT / "target" / "debug" / "daw-ai"


class McpClient:
    """Stdio JSON-RPC client for daw-mcp against a single .daw.json file."""

    def __init__(self, project_path: str | Path, timeout: float = 120.0) -> None:
        self.project_path = Path(project_path)
        if not self.project_path.is_absolute():
            self.project_path = (REPO_ROOT / self.project_path).resolve()
        self.timeout = timeout
        self._counter = 0
        self._proc = subprocess.Popen(
            [str(DAW_MCP_BIN), str(self.project_path)],
            cwd=str(REPO_ROOT),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
        )
        self._rpc(
            "initialize",
            {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "showcase-builder", "version": "1.0"},
            },
        )
        assert self._proc.stdin is not None
        self._proc.stdin.write(
            json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n"
        )
        self._proc.stdin.flush()

    def _rpc(self, method: str, params: dict) -> dict:
        assert self._proc.stdin is not None and self._proc.stdout is not None
        self._counter += 1
        req_id = self._counter
        payload = {"jsonrpc": "2.0", "id": req_id, "method": method, "params": params}
        self._proc.stdin.write(json.dumps(payload) + "\n")
        self._proc.stdin.flush()

        deadline = time.monotonic() + self.timeout
        while time.monotonic() < deadline:
            remaining = max(0.05, deadline - time.monotonic())
            ready, _, _ = select.select([self._proc.stdout], [], [], remaining)
            if not ready:
                raise TimeoutError(f"MCP call {method} timed out after {self.timeout}s")
            line = self._proc.stdout.readline()
            if not line:
                stderr = self._proc.stderr.read() if self._proc.stderr else ""
                raise RuntimeError(f"daw-mcp exited unexpectedly during {method}: {stderr}")
            try:
                resp = json.loads(line)
            except json.JSONDecodeError:
                continue
            if resp.get("id") != req_id:
                continue
            if "error" in resp:
                raise RuntimeError(f"MCP JSON-RPC error in {method}: {resp['error']}")
            result = resp["result"]
            if result.get("isError"):
                raise RuntimeError(f"MCP tool error in {method}: {result}")
            return result
        raise TimeoutError(f"MCP call {method} timed out")

    def call(self, name: str, args: dict | None = None) -> str:
        res = self._rpc("tools/call", {"name": name, "arguments": args or {}})
        parts = [c.get("text", "") for c in res.get("content", []) if c.get("type") == "text"]
        return "\n".join(parts)

    def close(self) -> None:
        if self._proc.stdin:
            try:
                self._proc.stdin.close()
            except OSError:
                pass
        try:
            self._proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self._proc.kill()
            self._proc.wait()

    def __enter__(self) -> "McpClient":
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        self.close()


def ffprobe_duration(path: str | Path) -> float:
    out = subprocess.check_output(
        [
            "ffprobe",
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            str(path),
        ],
        text=True,
    ).strip()
    return round(float(out), 2)


def render_wav(
    project_path: str | Path,
    wav_path: str | Path,
    sf2_path: str = "assets/GeneralUser.sf2",
) -> Path:
    proj = Path(project_path)
    if not proj.is_absolute():
        proj = (REPO_ROOT / proj).resolve()
    wav = Path(wav_path)
    if not wav.is_absolute():
        wav = (REPO_ROOT / wav).resolve()
    wav.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run(
        [str(DAW_AI_BIN), str(proj), "--export-wav", str(wav)],
        cwd=str(REPO_ROOT),
        check=True,
    )
    if not wav.exists() or wav.stat().st_size < 1024:
        raise RuntimeError(f"Rendered WAV is missing or too small: {wav}")
    return wav


def encode_mp3(wav_path: str | Path, mp3_path: str | Path) -> float:
    wav = Path(wav_path)
    mp3 = Path(mp3_path)
    mp3.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run(
        [
            "ffmpeg",
            "-y",
            "-v",
            "error",
            "-i",
            str(wav),
            "-codec:a",
            "libmp3lame",
            "-b:a",
            "192k",
            str(mp3),
        ],
        check=True,
    )
    return ffprobe_duration(mp3)


def render_mp3(
    project_path: str | Path,
    mp3_path: str | Path,
    sf2_path: str = "assets/GeneralUser.sf2",
) -> float:
    mp3 = Path(mp3_path)
    if not mp3.is_absolute():
        mp3 = (REPO_ROOT / mp3).resolve()
    tmp_wav = mp3.with_suffix(".tmp.wav")
    try:
        render_wav(project_path, tmp_wav, sf2_path=sf2_path)
        return encode_mp3(tmp_wav, mp3)
    finally:
        if tmp_wav.exists():
            tmp_wav.unlink()


def parse_metrics(raw: dict[str, str]) -> dict:
    """Extract clean numeric/flag metrics from raw daw-mcp outputs."""
    metrics: dict = {}
    listen_txt = raw.get("listen", "")
    m_peak = re.search(r"peak[:\s]+([+\-\d.]+)\s*dBFS", listen_txt, re.I)
    m_rms = re.search(r"RMS(?:\s+loudness)?[:\s]+([+\-\d.]+)\s*dBFS", listen_txt, re.I)
    m_clip = re.search(r"clipped(?:_samples)?[:\s]+(\d+)", listen_txt, re.I)
    m_corr = re.search(r"stereo\s+correlation\s+([+\-\d.]+)", listen_txt, re.I)
    if m_peak:
        metrics["peak_dbfs"] = float(m_peak.group(1))
    if m_rms:
        metrics["rms_dbfs"] = float(m_rms.group(1))
    if m_clip:
        metrics["clipped_samples"] = int(m_clip.group(1))
    elif "listen" in raw:
        metrics["clipped_samples"] = 0
    if m_corr:
        metrics["stereo_correlation"] = float(m_corr.group(1))

    mix_txt = raw.get("analyze_mix", "")
    m_lar = re.search(r"mean\s*LAR[:\s]+([+\-\d.]+)\s*dB", mix_txt, re.I)
    if m_lar:
        metrics["lead_lar_db"] = float(m_lar.group(1))

    arr_txt = raw.get("analyze_arrangement", "")
    m_dyn = re.search(r"dynamic[_\s]range[:\s]+([+\-\d.]+)\s*dB", arr_txt, re.I)
    if m_dyn:
        metrics["dynamic_range_db"] = float(m_dyn.group(1))

    return metrics


def verify_project(
    project_path: str | Path,
    lead_track_id: str | None = None,
    end_bar: int | None = None,
    check_tracks_span: tuple[int, int] | None = None,
) -> dict:
    """Run daw-mcp perceptual tools against a project and return raw + parsed report."""
    raw: dict[str, str] = {}
    with McpClient(project_path) as mcp:
        listen_args = {}
        if end_bar is not None:
            listen_args["start_bar"] = 0
            listen_args["end_bar"] = end_bar
        raw["listen"] = mcp.call("listen", listen_args)

        mix_args: dict = {}
        if lead_track_id:
            mix_args["lead_track_id"] = lead_track_id
        if end_bar is not None:
            mix_args["start_bar"] = 0
            mix_args["end_bar"] = end_bar
        raw["analyze_mix"] = mcp.call("analyze_mix", mix_args)
        raw["analyze_arrangement"] = mcp.call("analyze_arrangement", {})
        raw["analyze_groove"] = mcp.call("analyze_groove", {})
        if lead_track_id:
            # analyze_melody applies to melodic MIDI tracks; audio tracks may fail cleanly.
            try:
                mel_args: dict = {"track_id": lead_track_id}
                if end_bar is not None:
                    mel_args["start_bar"] = 0
                    mel_args["end_bar"] = end_bar
                raw["analyze_melody"] = mcp.call("analyze_melody", mel_args)
            except RuntimeError as exc:
                raw["analyze_melody_note"] = str(exc)
        if check_tracks_span is not None:
            s_bar, e_bar = check_tracks_span
            raw["check_tracks"] = mcp.call(
                "check_tracks", {"start_bar": s_bar, "end_bar": e_bar}
            )
    return {"raw": raw, "metrics": parse_metrics(raw)}


if __name__ == "__main__":
    with McpClient("examples/quickstart.daw.json") as c:
        out = c.call("list_clap_plugins")
    for needle in ("Surge XT", "OpenWurli", "Room Reverb", "Selene"):
        assert needle in out, f"Missing expected CLAP plugin: {needle}"
    print("Smoke test PASS: found Surge XT, OpenWurli, Room Reverb, Selene.")
