"""Local protocol test double; never inspects host processes or files except test state."""
import json
import os
from pathlib import Path
import sys
import time

mode = sys.argv[1]
marker = Path(sys.argv[2]) if len(sys.argv) > 2 else None
config = {}
for line in sys.stdin.buffer:
    q = json.loads(line)
    op = q["op"]
    if op == "configure" and any(g["name"] == "reject" for g in q["groups"]):
        print(json.dumps({"v": 1, "id": q["id"], "ok": False,
                          "error": {"code": "invalid_config", "message": "unknown group"}}), flush=True)
        continue
    if op == "configure" and mode == "stale-config" and any(
            not Path(d["path"]).is_dir() for d in q["directories"]):
        print(json.dumps({"v": 1, "id": q["id"], "ok": False,
                          "error": {"code": "invalid_config", "message": "directory missing"}}), flush=True)
        continue
    if op == "configure":
        config = {k: q[k] for k in ("groups", "directories")}
    if op == "sample":
        if mode == "bad-id":
            q["id"] = "wrong"
        elif mode == "hang":
            time.sleep(12)
        elif mode == "oversize":
            sys.stdout.buffer.write(b"a" * (9 * 1024 * 1024))
            sys.stdout.buffer.flush()
            continue
        elif mode in ("crash-once", "stale-config") and not marker.exists():
            marker.write_text("crash", encoding="utf-8")
            sys.exit(32)
    data = {"op": op, "config": config, "id": q["id"], "pid": os.getpid(),
            "include_disk": q.get("include_disk"), "include_threads": q.get("include_threads")}
    print(json.dumps({"v": 2 if mode == "wrong-version" else 1, "id": q["id"], "ok": True, "data": data}), flush=True)
    if op == "shutdown":
        if marker:
            marker.with_suffix(".closed").write_text("bye", encoding="utf-8")
        break
