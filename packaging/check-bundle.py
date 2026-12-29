"""Exercise the unpacked release in a fresh state, independently of system FFmpeg."""
import json
import os
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
import wave
from pathlib import Path


def check(root):
    suffix = ".exe" if os.name == "nt" else ""
    exe = root / ("liveloom-recorder" + suffix)
    models = root / "models"
    if {p.name for p in models.iterdir()} != {"zh", "zip", "ced"}:
        raise ValueError("Unexpected bundled model directories")
    for folder in ["zh", "ced", "zip"]:
        if (models / folder / "model.int8.onnx").stat().st_size < 1_000_000:
            raise ValueError(f"Incomplete {folder} model")
    env = {k: v for k, v in os.environ.items() if not k.startswith("LIVELOOM_")}
    env["PATH"] = str(Path(os.environ["SystemRoot"]) / "System32") if os.name == "nt" else "/nonexistent"
    env["LIVELOOM_UPDATE_API_BASE"] = "http://127.0.0.1:1"
    with tempfile.TemporaryDirectory() as folder:
        audio = Path(folder) / "probe.wav"
        with wave.open(str(audio), "wb") as wav:
            wav.setparams((1, 2, 16000, 0, "NONE", ""))
            wav.writeframes(bytes(64000))
        raw = subprocess.check_output(
            [exe, "detect-songs", "--input", audio, "--models", models],
            cwd=folder, env=env, timeout=90,
        )
        if json.loads(raw)["duration_ms"] != 2000:
            raise ValueError("Audio decode failed")
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = str(sock.getsockname()[1])
        url = f"http://127.0.0.1:{port}/api/v1/"
        proc = subprocess.Popen([exe, "serve", "--no-tray", "--port", port], cwd=folder, env=env)
        try:
            for _ in range(100):
                if proc.poll() is not None:
                    raise RuntimeError("Recorder exited during startup")
                try:
                    with urllib.request.urlopen(url + "settings", timeout=5) as response:
                        pipeline = json.load(response)["pipeline"]
                    break
                except urllib.error.URLError:
                    time.sleep(0.2)
            else:
                raise TimeoutError("Recorder console did not start")
            audio_config = pipeline["audio_subtitle"]
            if not (audio_config["enabled"] and audio_config["provider"] == "local_sherpa"
                    and audio_config["detect_songs"] and not pipeline["ai_analysis"]["enabled"]):
                raise ValueError("Unexpected first-run settings")
            request = urllib.request.Request(url + "pipeline/test-asr", data=b"{}",
                                             headers={"Content-Type": "application/json"})
            with urllib.request.urlopen(request, timeout=60) as response:
                result = json.load(response)
            if not result["ok"]:
                raise RuntimeError(result["message"])
            print(result["message"])
        finally:
            if proc.poll() is None:
                proc.terminate()
            proc.wait(timeout=10)


if __name__ == "__main__":
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="replace")
    check(Path(sys.argv[1]).resolve())
