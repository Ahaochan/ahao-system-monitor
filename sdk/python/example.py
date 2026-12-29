"""python sdk/python/example.py /absolute/path/to/sidecar"""
import asyncio
import json
import os
import sys
from monitor_client import MonitorClient


async def main():
    if len(sys.argv) != 2:
        raise SystemExit("usage: python example.py <sidecar-executable>")
    # A Windows venv may launch the actual Python interpreter as a separate
    # process. The smoke test needs the real host PID, not its launcher PID.
    if os.environ.get("AHAO_MONITOR_VERIFY_HOST_PID") == "1":
        print(f"ahao-monitor-host-pid:{os.getpid()}", file=sys.stderr, flush=True)
    async with MonitorClient(sys.argv[1]) as client:
        print(json.dumps(await client.hello(), ensure_ascii=True))
        await client.configure({"groups": [{"name": "python-host", "pids": [os.getpid()],
                                             "include_descendants": False}], "directories": []})
        for i in range(2):
            if i:
                await asyncio.sleep(1)
            print(json.dumps(await client.sample(include_threads=True), ensure_ascii=True))


if __name__ == "__main__":
    asyncio.run(main())
