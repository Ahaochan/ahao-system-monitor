"""Real harmless native-platform smoke test; optional psutil cross-check (no install)."""
import json
import os
import queue
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

try:
    import psutil
except ImportError:
    psutil = None

def thread_visibility(sample, process, native_tid):
    if not process["threads"]:
        assert sys.platform == "darwin" and "thread_scope_partial" in sample["issues"]
        assert "thread_snapshot:macos_external_inspect_port_unavailable" in process["issues"]
        return "macos_external_unavailable"
    assert any(t["tid"] == native_tid for t in process["threads"]), process["threads"]
    for thread in process["threads"]:
        assert isinstance(thread["tid"], int) and thread["tid"] > 0
        if thread["created_100ns"] is None:
            assert sys.platform == "darwin" and "thread_created:unavailable_on_macos" in thread["issues"]
        else:
            assert isinstance(thread["created_100ns"], str) and thread["created_100ns"].isdigit()
    return "native_tid_verified"


if not __debug__:
    raise SystemExit("Do not pass -O: this check uses assertions.")

root = Path(__file__).resolve().parents[1]
default_binary = "ahao-system-monitor.exe" if os.name == "nt" else "ahao-system-monitor"
exe = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else root / 'dist' / default_binary
assert exe.is_file(), exe
cache = root / '.build-cache'
cache.mkdir(exist_ok=True)
with tempfile.TemporaryDirectory(prefix='smoke-', dir=cache) as td:
    folder = Path(td).resolve(strict=True)
    (folder / 'fixture.bin').write_bytes(b'x' * 8192)
    worker = subprocess.Popen([str(exe)], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.DEVNULL, text=True, encoding='utf-8',
                              creationflags=getattr(subprocess, 'CREATE_NO_WINDOW', 0))
    lines = queue.Queue()
    def read_responses():
        for line in worker.stdout:
            lines.put(line)
        lines.put(None)
    reader = threading.Thread(target=read_responses, name='smoke-reader', daemon=True)
    reader.start()
    counter = 0
    durations = []
    def request(op, **params):
        global counter
        counter += 1
        token = str(counter)
        t = time.perf_counter()
        worker.stdin.write(json.dumps({'v': 2, 'id': token, 'op': op, **params}) + '\n')
        worker.stdin.flush()
        line = lines.get(timeout=15)
        assert line is not None, 'sidecar exited'
        response = json.loads(line)
        assert response['id'] == token and response['v'] == 2 and response['ok'], response
        if op == 'sample':
            durations.append(round((time.perf_counter()-t)*1000, 2))
        return response['data']
    try:
        hello = request('hello')
        assert hello['protocol_version'] == 2
        assert 'async_disk' in hello['capabilities']
        pid = os.getpid()
        request('configure', groups=[{'name':'self','pids':[pid],'include_descendants': False},
                                    {'name':'overlap','pids':[pid],'include_descendants': False}],
                directories=[{'name':'fixture','path': str(folder)}])
        first = request('sample', include_disk=True, include_threads=True)
        assert len(first['processes']) == 1
        p1 = first['processes'][0]
        assert p1['pid'] == pid and set(p1['groups']) == {'self','overlap'}
        assert p1['cpu_single_percent'] is None and isinstance(p1['created_100ns'], str)
        assert p1['rss_bytes'] > 0
        visibility = thread_visibility(first, p1, threading.get_native_id())
        d = first['directories'][0]
        assert d['status'] in ('scanning', 'ready'), d
        deadline = time.perf_counter() + 5.0
        while d['status'] == 'scanning' and time.perf_counter() < deadline:
            time.sleep(0.02)
            d = request('scan_disk', names=[])['directories'][0]
        assert d['status'] == 'ready' and d['bytes'] == 8192 and d['files'] == 1 and not d['partial'], d
        assert d['scanned_at_ms'] and d['volume_total_bytes'] >= d['volume_available_bytes'] > 0
        # Verify explicit non-blocking scan_disk picks up newly added files
        (folder / 'extra.bin').write_bytes(b'y' * 4096)
        queued = request('scan_disk', names=['fixture'])
        assert queued['queued'] == 1
        deadline2 = time.perf_counter() + 5.0
        d2 = queued['directories'][0]
        while (d2['scanning'] or d2['bytes'] != 12288) and time.perf_counter() < deadline2:
            time.sleep(0.02)
            d2 = request('scan_disk', names=[])['directories'][0]
        assert d2['status'] == 'ready' and d2['bytes'] == 12288 and d2['files'] == 2 and not d2['partial'], d2
        t = time.perf_counter()
        cpu0 = time.process_time()
        while time.perf_counter() - t < 0.30:
            pass
        time.sleep(0.7)
        second = request('sample', include_threads=True)
        p2 = second['processes'][0]
        assert p2["pid"] == pid and p2["created_100ns"] == p1["created_100ns"]
        thread_visibility(second, p2, threading.get_native_id())
        assert second['timestamp_ms'] > first['timestamp_ms']
        assert p2['cpu_single_percent'] is not None and p2['cpu_single_percent'] > 0
        assert abs(p2['cpu_single_percent']/second['logical_cores'] - p2['cpu_machine_percent']) < 1e-8
        expected = (time.process_time()-cpu0)/(time.perf_counter()-t)*100
        assert abs(p2['cpu_single_percent']-expected) < 20, (expected,p2['cpu_single_percent'])
        metrics = {'version': hello['version'], 'binary_bytes': exe.stat().st_size,
                   'disk_fixture_bytes': d['bytes'], 'threads': len(p2['threads']),
                   'external_thread_visibility': visibility,
                   'cpu_single_percent': round(p2['cpu_single_percent'],2),
                   'cpu_reference_percent': round(expected,2)}
        if psutil is not None:
            proc = psutil.Process(pid)
            try:
                ref = proc.memory_full_info()
            except (psutil.AccessDenied, NotImplementedError):
                ref = proc.memory_info()
            # Working sets are live measurements; allow modest concurrent allocation/working-set variation.
            assert abs(p2['rss_bytes']-ref.rss) <= max(8*1024**2, ref.rss*0.2)
            if p2['uss_bytes'] is not None and hasattr(ref,'uss'):
                assert abs(p2['uss_bytes']-ref.uss) <= max(8*1024**2, ref.uss*0.2)
            sp = psutil.Process(worker.pid)
            own0 = sum(sp.cpu_times()[:2]); interval = time.perf_counter()
            for _ in range(3):
                time.sleep(2.0)
                request('sample', include_threads=True)
            own_delta = sum(sp.cpu_times()[:2])-own0
            metrics.update(psutil_version=psutil.__version__, sample_interval_seconds=2, rss_bytes=p2['rss_bytes'],
                           rss_reference=ref.rss, uss_bytes=p2['uss_bytes'],
                           uss_reference=getattr(ref,'uss',None),
                           sidecar_rss_bytes=sp.memory_info().rss,
                           sidecar_cpu_single_percent=round(own_delta/(time.perf_counter()-interval)*100,2))
        if sys.platform == "darwin":
            # The adapter can inspect its own Mach task; the test host is an
            # external process. Verify both paths without asking for task ports.
            request("configure", groups=[{"name": "collector", "pids": [worker.pid], "include_descendants": False}])
            own = request("sample", include_threads=True)["processes"][0]
            assert own["pid"] == worker.pid and own["rss_bytes"] > 0
            assert own["threads"] and all(t["tid"] > 0 and
                (t["created_100ns"] is not None or "thread_created:unavailable_on_macos" in t["issues"])
                for t in own["threads"])
            metrics["collector_thread_count"] = len(own["threads"])
        request('shutdown')
        assert worker.wait(timeout=5) == 0
        metrics['sample_roundtrip_ms'] = durations
        print(json.dumps(metrics,ensure_ascii=False,indent=2))
    finally:
        if worker.poll() is None:
            worker.terminate()
            try:
                worker.wait(timeout=5)
            except subprocess.TimeoutExpired:
                worker.kill()
                worker.wait(timeout=5)
        reader.join(timeout=5)
        worker.stdin.close()
        worker.stdout.close()
