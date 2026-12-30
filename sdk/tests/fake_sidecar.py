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
        print(json.dumps({"v": 2, "id": q["id"], "ok": False,
                          "error": {"code": "invalid_config", "message": "unknown group"}}), flush=True)
        continue
    if op == "configure" and mode == "stale-config" and any(
            not Path(d["path"]).is_dir() for d in q["directories"]):
        print(json.dumps({"v": 2, "id": q["id"], "ok": False,
                          "error": {"code": "invalid_config", "message": "directory missing"}}), flush=True)
        continue
    if op == "configure":
        config = {k: q[k] for k in ("groups", "directories")}
    if op == "sample":
        if mode in ("response-limit", "response-limit-plus-one"):
            prefix = json.dumps({"v": 2, "id": q["id"], "ok": True, "data": ""},
                                separators=(",", ":")).encode("utf-8")[:-2]
            tail = b'"}\n'
            size = 8 * 1024 * 1024 + (mode == "response-limit-plus-one")
            sys.stdout.buffer.write(prefix + b"x" * (size - len(prefix) - len(tail)) + tail)
            sys.stdout.buffer.flush()
            continue
        if mode == "bad-id":
            q["id"] = "wrong"
        elif mode == "hang":
            time.sleep(12)
        elif mode == "oversize":
            sys.stdout.buffer.write(b"a" * (9 * 1024 * 1024))
            sys.stdout.buffer.flush()
            continue
        elif mode in ("crash-once", "stale-config", "request-limit-crash-once") and not marker.exists():
            marker.write_text("crash", encoding="utf-8")
            sys.exit(32)
    data = {"op": op, "config": config, "id": q["id"], "pid": os.getpid(),
            "include_disk": q.get("include_disk"), "include_threads": q.get("include_threads"),
            "names": q.get("names")}
    if mode in ("request-limit", "request-limit-crash-once"):
        data["request_bytes"] = len(line) - 1
    print(json.dumps({"v": 1 if mode == "wrong-version" else 2, "id": q["id"], "ok": True, "data": data}), flush=True)
    if op == "shutdown":
        if mode == "slow-close":
            # Ack, then deliberately stay alive during the SDK's graceful
            # shutdown window. The SDK must reap only this owned process.
            time.sleep(5)
        if marker:
            marker.with_suffix(".closed").write_text("bye", encoding="utf-8")
        break
