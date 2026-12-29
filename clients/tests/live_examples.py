"""Windows integration smoke: both SDKs, their real host PID, and the built exe."""
import json
import os
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]


def verify(command, group):
    with subprocess.Popen(command, cwd=ROOT, shell=False, stdin=subprocess.DEVNULL,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"}) as proc:
        try:
            stdout, stderr = proc.communicate(timeout=35)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.communicate()
            raise
        if proc.returncode:
            raise RuntimeError(f"{group} failed: {stderr.decode(errors='replace')[:500]}")
        hello, before, after = [json.loads(line) for line in stdout.splitlines()]
        assert hello["protocol_version"] == 1 and hello["name"] == "ahao-system-monitor"
        assert after["timestamp_ms"] > before["timestamp_ms"] and after["logical_cores"] >= 1
        for row in (before, after):
            processes = row["processes"]
            assert len(processes) == 1
            p = processes[0]
            assert p["pid"] == proc.pid and p["groups"] == [group], p.get("issues")
            assert p["rss_bytes"] > 0 and len(p["threads"]) >= 1, p.get("issues")
            assert row["directories"] == []
        cpu = after["processes"][0]["cpu_machine_percent"]
        assert cpu is not None and 0 <= cpu <= 100, cpu
        print(f"{group}: pass; own PID matched, {len(after['processes'][0]['threads'])} threads, two frames")


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Do not pass -O: this check uses assertions.")
    if len(sys.argv) != 2:
        raise SystemExit("usage: python -B clients/tests/live_examples.py <sidecar-executable>")
    binary = str(Path(sys.argv[1]).resolve(strict=True))
    verify([sys.executable, "-B", "clients/python/example.py", binary], "python-host")
    verify(["node", "clients/node/example.mjs", binary], "node-host")
