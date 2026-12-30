"""Native integration smoke: both SDKs, their real host PID, and a platform binary."""
import json
import os
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]


def verify(command, group):
    with subprocess.Popen(command, cwd=ROOT, shell=False, stdin=subprocess.DEVNULL,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1",
                               "AHAO_MONITOR_VERIFY_HOST_PID": "1"}) as proc:
        try:
            stdout, stderr = proc.communicate(timeout=35)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.communicate()
            raise
        if proc.returncode:
            raise RuntimeError(f"{group} failed: {stderr.decode(errors='replace')[:500]}")
        # Verify against an independent marker emitted by the host itself,
        # never against the sidecar sample or the Windows venv launcher PID.
        prefix = b"ahao-monitor-host-pid:"
        markers = [line[len(prefix):] for line in stderr.splitlines() if line.startswith(prefix)]
        assert len(markers) == 1 and markers[0].isdigit(), (group, "invalid host PID marker", stderr)
        host_pid = int(markers[0])
        assert host_pid > 0
        hello, before, after = [json.loads(line) for line in stdout.splitlines()]
        assert hello["protocol_version"] == 2 and hello["name"] == "ahao-system-monitor"
        assert after["timestamp_ms"] > before["timestamp_ms"] and after["logical_cores"] >= 1
        for row in (before, after):
            processes = row["processes"]
            assert len(processes) == 1
            p = processes[0]
            assert p["pid"] == host_pid and p["groups"] == [group], (host_pid, p["pid"], p.get("issues"))
            assert p["rss_bytes"] > 0 and isinstance(p["created_100ns"], str), p.get("issues")
            if not p["threads"]:
                assert sys.platform == "darwin" and "thread_scope_partial" in row["issues"]
                assert "thread_snapshot:macos_external_inspect_port_unavailable" in p["issues"]
            else:
                assert all(isinstance(t["tid"], int) and t["tid"] > 0 for t in p["threads"])
                assert any(t["created_100ns"] is not None for t in p["threads"]) or (
                    sys.platform == "darwin" and all("thread_created:unavailable_on_macos" in t["issues"]
                                                       for t in p["threads"]))
            assert row["directories"] == []
        cpu = after["processes"][0]["cpu_machine_percent"]
        assert cpu is not None and 0 <= cpu <= 100, cpu
        visibility = after["processes"][0]["threads"]
        print(f"{group}: pass; own PID matched, " +
              (f"{len(visibility)} observed threads" if visibility else "external thread scope unavailable (macOS)") +
              ", two frames")


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Do not pass -O: this check uses assertions.")
    if len(sys.argv) != 2:
        raise SystemExit("usage: python -B sdk/tests/live_examples.py <sidecar-executable>")
    binary = str(Path(sys.argv[1]).resolve(strict=True))
    verify([sys.executable, "-B", "sdk/python/example.py", binary], "python-host")
    verify(["node", "sdk/node/example.mjs", binary], "node-host")
