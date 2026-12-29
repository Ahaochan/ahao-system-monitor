"""Real harmless Windows smoke test; optional psutil cross-check (no install)."""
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

root = Path(__file__).resolve().parents[1]
exe = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else root / 'dist' / 'ahao-system-monitor.exe'
assert exe.is_file(), exe
cache = root / '.build-cache'
cache.mkdir(exist_ok=True)
with tempfile.TemporaryDirectory(prefix='smoke-', dir=cache) as td:
    folder = Path(td)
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
        worker.stdin.write(json.dumps({'v': 1, 'id': token, 'op': op, **params}) + '\n')
        worker.stdin.flush()
        line = lines.get(timeout=15)
        assert line is not None, 'sidecar exited'
        response = json.loads(line)
        assert response['id'] == token and response['v'] == 1 and response['ok'], response
        if op == 'sample':
            durations.append(round((time.perf_counter()-t)*1000, 2))
        return response['data']
    try:
        hello = request('hello')
        assert hello['protocol_version'] == 1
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
        assert any(t['tid'] == threading.get_native_id() for t in p1['threads'])
        d = first['directories'][0]
        assert d['bytes'] == 8192 and d['files'] == 1 and not d['partial']
        assert d['volume_total_bytes'] >= d['volume_available_bytes'] > 0
        t = time.perf_counter()
        cpu0 = time.process_time()
        while time.perf_counter() - t < 0.30:
            pass
        time.sleep(0.7)
        second = request('sample', include_threads=True)
        p2 = second['processes'][0]
        assert second['timestamp_ms'] > first['timestamp_ms']
        assert p2['cpu_single_percent'] is not None and p2['cpu_single_percent'] > 0
        assert abs(p2['cpu_single_percent']/second['logical_cores'] - p2['cpu_machine_percent']) < 1e-8
        expected = (time.process_time()-cpu0)/(time.perf_counter()-t)*100
        assert abs(p2['cpu_single_percent']-expected) < 20, (expected,p2['cpu_single_percent'])
        metrics = {'version': hello['version'], 'binary_bytes': exe.stat().st_size,
                   'disk_fixture_bytes': d['bytes'], 'threads': len(p2['threads']),
                   'cpu_single_percent': round(p2['cpu_single_percent'],2),
                   'cpu_reference_percent': round(expected,2)}
        if psutil is not None:
            proc = psutil.Process(pid)
            ref = proc.memory_full_info()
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
        request('shutdown')
        assert worker.wait(timeout=5) == 0
        metrics['sample_roundtrip_ms'] = durations
        print(json.dumps(metrics,ensure_ascii=False,indent=2))
    finally:
        if worker.poll() is None:
            worker.terminate()
            worker.wait(timeout=5)
        worker.stdin.close()
        worker.stdout.close()
