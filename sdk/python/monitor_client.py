"""Local v1 sidecar transport. Own one instance per host application/event loop."""
import asyncio
import copy
import json
import os
import subprocess
import time

_REQUEST_LIMIT = 64 * 1024
_RESPONSE_LIMIT = 8 * 1024 * 1024


class RemoteError(Exception):
    """The sidecar rejected a request; the protocol connection is still usable."""
    def __init__(self, payload):
        self.code = payload.get("code", "remote_error")
        super().__init__(str(payload.get("message", self.code)))


class TransportError(Exception):
    """No trustworthy sample is available. Do not substitute zero."""


class MonitorClient:
    def __init__(self, executable, args=(), *, timeout=10, backoff=0.25):
        if not (0 < timeout <= 120 and 0 <= backoff <= 10):
            raise ValueError("invalid timeout/backoff seconds")
        self._argv = (os.fspath(executable), *args)
        self._timeout, self._base = timeout, backoff
        self._lock = asyncio.Lock()
        self._proc = self._config = None
        self._seq = self._failures = 0
        self._next = 0.0
        self._closed = False

    async def __aenter__(self):
        return self

    async def __aexit__(self, *_):
        await self.close()

    async def _exchange(self, op, fields):
        proc = self._proc
        self._seq += 1
        rid = str(self._seq)
        raw = json.dumps({**fields, "v": 1, "id": rid, "op": op},
                         ensure_ascii=False, allow_nan=False).encode("utf-8") + b"\n"
        if len(raw) > _REQUEST_LIMIT:
            raise ValueError("request exceeds 64 KiB")
        try:
            async with asyncio.timeout(self._timeout):
                proc.stdin.write(raw)
                await proc.stdin.drain()
                line = await proc.stdout.readline()
            if not line.endswith(b"\n") or len(line) > _RESPONSE_LIMIT:
                raise TransportError("incomplete or oversized response")
            reply = json.loads(line.decode("utf-8"))
            if (not isinstance(reply, dict) or type(reply.get("v")) is not int
                    or reply["v"] != 1 or reply.get("id") != rid
                    or type(reply.get("ok")) is not bool):
                raise TransportError("invalid reply envelope or correlation ID")
            if not reply["ok"] and isinstance(reply.get("error"), dict):
                raise RemoteError(reply["error"])
            if not reply["ok"] or "data" not in reply:
                raise TransportError("invalid reply payload")
            return reply["data"]
        except (ValueError, OSError, TimeoutError, RecursionError) as exc:
            raise TransportError(f"{op}: {type(exc).__name__}") from exc

    async def _dispose(self, graceful=False):
        proc, self._proc = self._proc, None
        if proc is None:
            return
        if graceful and proc.returncode is None:
            try:
                proc.stdin.close()
                await asyncio.wait_for(proc.wait(), 1.0)
            except (TimeoutError, OSError):
                pass
        if proc.returncode is None:
            try:
                proc.kill()
            except ProcessLookupError:
                pass
        # Drain after a kill so a full stdout pipe cannot block process reaping.
        try:
            async with asyncio.timeout(2):
                while await proc.stdout.read(65536):
                    pass
                await proc.wait()
        except (TimeoutError, OSError):
            pass

    async def _request(self, op, fields):
        async with self._lock:
            if self._closed:
                raise RuntimeError("client is closed")
            remaining = self._next - time.monotonic()
            if remaining > 0:
                raise TransportError(f"sidecar cooling down: {remaining:.2f}s")
            fresh = False
            try:
                if self._proc is not None and self._proc.returncode is not None:
                    await self._dispose()
                if self._proc is None:
                    self._proc = await asyncio.wait_for(asyncio.create_subprocess_exec(
                        *self._argv, stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
                        stderr=asyncio.subprocess.DEVNULL, limit=_RESPONSE_LIMIT,
                        creationflags=(subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0)),
                        self._timeout)
                    fresh = True
                    # A replacement config must be able to repair an invalid saved config.
                    if self._config is not None and op != "configure":
                        try:
                            await self._exchange("configure", self._config)
                        except RemoteError as exc:
                            raise TransportError("could not restore last accepted configuration") from exc
                result = await self._exchange(op, fields)
                self._failures = 0
                if op == "configure":
                    self._config = fields
                return result
            except (RemoteError, ValueError, TypeError, RecursionError, OverflowError):
                if fresh and op == "configure":
                    # No accepted state exists in this child. Keep the last successful config.
                    await self._dispose()
                raise
            except asyncio.CancelledError:
                await self._dispose()
                raise
            except (TransportError, OSError, TimeoutError) as exc:
                self._next = time.monotonic() + min(10, self._base * 2**min(self._failures, 6))
                self._failures += 1
                await self._dispose()
                raise TransportError(str(exc)) from exc

    async def hello(self):
        return await self._request("hello", {})

    async def configure(self, config):
        fields = {k: copy.deepcopy(config.get(k, [])) for k in ("groups", "directories")}
        return await self._request("configure", fields)

    async def sample(self, *, include_disk=False, include_threads=False):
        return await self._request("sample", {"include_disk": include_disk, "include_threads": include_threads})

    async def close(self):
        async with self._lock:
            if self._closed:
                return
            self._closed = True
            try:
                if self._proc is not None:
                    await self._exchange("shutdown", {})
            except (RemoteError, TransportError):
                pass
            finally:
                await self._dispose(graceful=True)
