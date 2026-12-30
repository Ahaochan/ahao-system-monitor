"""Exercise the local sidecar on this process and one private fixture, without external data.

Example: python -B scripts/soak_metrics.py dist/ahao-system-monitor.exe --duration 600 --interval 2
psutil is optional: without it, functional and timing checks still run but resource trends are unverified.
"""
import argparse
import json
import math
import os
from pathlib import Path
import queue
import statistics
import subprocess
import sys
import tempfile
import threading
import time

try:
    import psutil
except ImportError:
    psutil = None

ROOT = Path(__file__).resolve().parents[1]
MAX_LINE = 8 * 1024 * 1024


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def percentile(numbers, p):
    """Nearest-rank percentile, including the tail for a short run."""
    ordered = sorted(numbers)
    return ordered[max(0, math.ceil(len(ordered) * p) - 1)]


def summary(numbers):
    if not numbers:
        return None
    return {
        "count": len(numbers),
        "min": min(numbers),
        "median": statistics.median(numbers),
        "p95": percentile(numbers, .95),
        "max": max(numbers),
    }


def growth_report(series, absolute_budget, fractional_budget, duration):
    # Omit the initial warm-up and compare median early/late windows; a burst
    # alone does not establish sustained growth, and a short pulse is not a soak.
    if not series or any(value is None for value in series):
        return {"status": "unavailable"}
    settled = series[3:]
    if duration < 60 or len(settled) < 20:
        return {"status": "inconclusive_short", "observed": summary(series)}
    window = min(30, len(settled) // 4)
    initial = statistics.median(settled[:window])
    final = statistics.median(settled[-window:])
    budget = max(absolute_budget, math.ceil(initial * fractional_budget))
    return {
        "status": "over_budget" if final - initial > budget else "within_budget",
        "observed": summary(series),
        "window_points": window,
        "initial_median": initial,
        "final_median": final,
        "median_growth": final - initial,
        "allowed_growth": budget,
    }


def run(exe, duration, interval):
    cache = ROOT / ".build-cache"
    cache.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="soak-", dir=cache) as td:
        folder = Path(td).resolve(strict=True)
        (folder / "fixture.bin").write_bytes(b"x" * 8192)
        proc = subprocess.Popen([str(exe)], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                stderr=subprocess.DEVNULL,
                                creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
        rows = queue.Queue(maxsize=4)

        def publish(row):
            try:
                rows.put_nowait(row)
            except queue.Full:
                # The peer emitted more unsolicited lines than the bounded queue.
                # It is a protocol error, not a reason for a reader to hang.
                return False
            return True

        def read_responses():
            try:
                while True:
                    line = proc.stdout.readline(MAX_LINE + 1)
                    if not line:
                        publish(EOFError("sidecar closed stdout"))
                        return
                    if len(line) > MAX_LINE or not line.endswith(b"\n"):
                        publish(RuntimeError("oversized or incomplete response"))
                        return
                    if not publish(line):
                        return
            except Exception as exc:
                publish(exc)

        reader = threading.Thread(target=read_responses, name="soak-reader", daemon=True)
        request_id = 0
        started = None
        latencies = []
        rss = []
        resource_counts = []
        count_key = "handles" if os.name == "nt" else "file_descriptors"
        thread_visibility = set()
        cpu_samples = []
        missed = 0
        warnings = set()

        def request(op, **params):
            nonlocal request_id
            request_id += 1
            token = str(request_id)
            begin = time.monotonic()
            command = json.dumps({"v": 2, "id": token, "op": op, **params}, ensure_ascii=False)
            proc.stdin.write(command.encode("utf-8") + b"\n")
            proc.stdin.flush()
            try:
                line = rows.get(timeout=15)
            except queue.Empty as exc:
                raise RuntimeError(f"{op} response timed out") from exc
            if isinstance(line, BaseException):
                raise RuntimeError(f"{op}: {line}") from line
            result = json.loads(line.decode("utf-8"))
            require(result["id"] == token and result["v"] == 2 and result["ok"], f"{op} failed: {result}")
            return result["data"], time.monotonic() - begin

        try:
            reader.start()
            observed = psutil.Process(proc.pid) if psutil is not None else None

            def resource(call, metric):
                try:
                    return call()
                except (psutil.AccessDenied, NotImplementedError, AttributeError):
                    warnings.add(f"{metric} unavailable")
                    return None

            info, _ = request("hello")
            require(info["protocol_version"] == 2 and info["name"] == "ahao-system-monitor", "unexpected hello")
            pid = os.getpid()
            request("configure",
                    groups=[{"name": "soak-self", "pids": [pid], "include_descendants": False}],
                    directories=[{"name": "fixture", "path": str(folder)}])
            disk_ready_deadline = time.monotonic() + 5.0
            while time.monotonic() < disk_ready_deadline:
                probe, _ = request("scan_disk", names=[])
                if probe["directories"] and probe["directories"][0]["status"] == "ready":
                    break
                time.sleep(0.02)
            initial_process = None
            started = time.monotonic()
            deadline = started + duration
            due = started
            while True:
                time.sleep(max(0, min(due, deadline) - time.monotonic()))
                value, latency = request("sample", include_disk=True, include_threads=True)
                timestamp = time.monotonic()
                latencies.append(latency * 1000)
                require(len(value["processes"]) == 1, "expected exactly one scoped test process")
                p = value["processes"][0]
                require(p["pid"] == pid and p["groups"] == ["soak-self"], "wrong process scope")
                require(isinstance(p["created_100ns"], str) and p["created_100ns"].isdigit(), "missing process identity")
                if initial_process is None:
                    initial_process = p["created_100ns"]
                    require(p["cpu_single_percent"] is None, "first sample must be a CPU warm-up")
                else:
                    require(p["created_100ns"] == initial_process and p["cpu_single_percent"] is not None,
                            "process identity changed or CPU sample missing")
                require(p["rss_bytes"] is not None and p["rss_bytes"] > 0, "missing process resident memory")
                if not p["threads"]:
                    require(sys.platform == "darwin" and "thread_scope_partial" in value["issues"] and
                            "thread_snapshot:macos_external_inspect_port_unavailable" in p["issues"],
                            "missing own live thread without a platform diagnosis")
                    thread_visibility.add("macos_external_unavailable")
                else:
                    require(any(t["tid"] == threading.get_native_id() for t in p["threads"]), "missing own native thread")
                    thread_visibility.add("native_tid_verified")
                require(len(value["directories"]) == 1, "expected one fixture directory")
                d = value["directories"][0]
                require(d["name"] == "fixture" and d["status"] == "ready" and d["bytes"] == 8192 and d["files"] == 1 and not d["partial"],
                        "fixture size/count or complete scan changed")
                if len(latencies) % 5 == 0:
                    request("scan_disk")

                if observed is not None:
                    rss.append(resource(lambda: observed.memory_info().rss, "RSS"))
                    resource_counts.append(resource(lambda: observed.num_handles() if os.name == "nt"
                                                    else observed.num_fds(), count_key))
                    cpu = resource(lambda: sum(observed.cpu_times()[:2]), "CPU")
                    cpu_samples.append((time.monotonic(), cpu))

                timestamp = time.monotonic()
                if timestamp >= deadline:
                    break
                due += interval
                if due <= timestamp:
                    skipped = int((timestamp - due) // interval) + 1
                    missed += skipped
                    due += skipped * interval

            elapsed = time.monotonic() - started
            request("shutdown")
            require(proc.wait(timeout=5) == 0, "nonzero process exit")
            latency_stats = summary(latencies)
            timing_ok = latency_stats["p95"] <= interval * 1000 and missed <= max(1, math.floor(len(latencies) * .05))
            rss_result = growth_report(rss, 8 * 1024 * 1024, .5, elapsed)
            count_result = growth_report(resource_counts, 12, .25, elapsed)
            cpu_complete = len(cpu_samples) >= 2 and all(value is not None for _, value in cpu_samples)
            cpu_result = {"status": "unavailable"}
            if cpu_complete:
                percents = []
                for (t0, c0), (t1, c1) in zip(cpu_samples, cpu_samples[1:]):
                    require(t1 > t0 and c1 >= c0, "nonmonotonic sidecar CPU accounting")
                    percents.append((c1 - c0) / (t1 - t0) * 100)
                width = min(30, max(1, len(percents) // 4))
                cpu_result = {
                    "status": "observed",
                    "mean_single_core_percent": (cpu_samples[-1][1] - cpu_samples[0][1]) /
                                                (cpu_samples[-1][0] - cpu_samples[0][0]) * 100,
                    "initial_median_percent": statistics.median(percents[:width]),
                    "final_median_percent": statistics.median(percents[-width:]),
                    "distribution": summary(percents),
                }

            resource_failed = any(r["status"] == "over_budget" for r in (rss_result, count_result))
            resources_verified = cpu_complete and all(r["status"] == "within_budget" for r in (rss_result, count_result))
            result = "failed" if resource_failed or not timing_ok else (
                "within_observed_budgets" if resources_verified else "functional_only")
            report = {
                "result": result, "version": info["version"], "elapsed_seconds": elapsed,
                "interval_seconds": interval, "samples": len(latencies), "missed_slots": missed,
                "timing_within_budget": timing_ok, "roundtrip_ms": latency_stats,
                "functional": "passed", "psutil_version": getattr(psutil, "__version__", None),
                "rss_bytes": rss_result, count_key: count_result, "cpu": cpu_result,
                "resource_count_kind": count_key, "external_thread_visibility": sorted(thread_visibility),
                "warnings": sorted(warnings),
                "interpretation": ("Local fixed-load checks only. RSS and handle/descriptor counts use median "
                                   "growth budgets after warm-up; CPU is observed, not capped. "
                                   "A pass does not prove absence of leaks or other workload regressions."),
            }
            return report, 1 if result == "failed" else 0
        finally:
            # Always close/reap only the exact process that this test created.
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=5)
            if reader.ident is not None:
                reader.join(timeout=5)
            proc.stdin.close()
            proc.stdout.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executable", type=Path)
    parser.add_argument("--duration", type=float, default=600, help="requested seconds (default: 600)")
    parser.add_argument("--interval", type=float, default=2, help="seconds between samples (default: 2)")
    args = parser.parse_args()
    if not (0.2 <= args.interval <= 60 and 3 * args.interval <= args.duration <= 86400 and
            args.duration / args.interval <= 20000):
        parser.error("require interval 0.2..60s, duration >= 3 intervals and <= 86400s, <= 20000 scheduled samples")
    try:
        executable = args.executable.resolve(strict=True)
        require(executable.is_file(), "sidecar executable must be a file")
        report, code = run(executable, args.duration, args.interval)
    except Exception as exc:
        report, code = {"result": "failed", "functional": "failed", "error": str(exc)}, 1
    print(json.dumps(report, ensure_ascii=False, indent=2))
    return code


if __name__ == "__main__":
    sys.exit(main())
