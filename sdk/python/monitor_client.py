"""Local v2 sidecar transport. Own one instance per host application/event loop."""
import asyncio
import copy
from collections.abc import Mapping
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
        self._close_task = self._dispose_task = None

    async def __aenter__(self):
        return self

    async def __aexit__(self, *_):
        await self.close()

    async def _exchange(self, op, fields):
        proc = self._proc
        self._seq += 1
        rid = str(self._seq)
        raw = json.dumps({**fields, "v": 2, "id": rid, "op": op},
                         ensure_ascii=False, allow_nan=False, separators=(",", ":")).encode("utf-8")
        if len(raw) > _REQUEST_LIMIT:
            raise ValueError("request exceeds 64 KiB (JSON content)")
        raw += b"\n"
        try:
            async with asyncio.timeout(self._timeout):
                proc.stdin.write(raw)
                await proc.stdin.drain()
                line = await proc.stdout.readline()
            if not line.endswith(b"\n") or len(line) > _RESPONSE_LIMIT:
                raise TransportError("incomplete or oversized response")
            reply = json.loads(line.decode("utf-8"))
            if (not isinstance(reply, dict) or type(reply.get("v")) is not int
                    or reply["v"] != 2 or reply.get("id") != rid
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
        # Disposal outlives cancellation of any single caller. Do not spawn a
        # replacement before the previous owned child has been reaped.
        if self._dispose_task is None:
            proc, self._proc = self._proc, None
            if proc is None:
                return
            self._dispose_task = asyncio.create_task(self._reap(proc, graceful))
        task = self._dispose_task
        await asyncio.shield(task)
        if self._dispose_task is task:
            self._dispose_task = None

    async def _reap(self, proc, graceful):
        if graceful and proc.returncode is None:
            try:
                proc.stdin.close()
                await asyncio.wait_for(proc.wait(), 1.0)
            except (TimeoutError, OSError):
                pass
            finally:
                if proc.returncode is None:
                    try:
                        proc.kill()
                    except ProcessLookupError:
                        pass
        elif proc.returncode is None:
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
        if self._close_task is not None:
            raise RuntimeError("client is closed")
        async with self._lock:
            if self._closed:
                raise RuntimeError("client is closed")
            remaining = self._next - time.monotonic()
            if remaining > 0:
                raise TransportError(f"sidecar cooling down: {remaining:.2f}s")
            fresh = False
            try:
                if self._dispose_task is not None:
                    await self._dispose()
                if self._proc is not None and self._proc.returncode is not None:
                    await self._dispose()
                if self._proc is None:
                    self._proc = await asyncio.wait_for(asyncio.create_subprocess_exec(
                        *self._argv, stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
                        stderr=asyncio.subprocess.DEVNULL, limit=_RESPONSE_LIMIT,
                        creationflags=(subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0)),
                        self._timeout)
                    # Correlation is per transport. Keep the first replay ID
                    # short enough for any formerly accepted 64 KiB request.
                    self._seq = 0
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
        if not isinstance(config, Mapping):
            raise TypeError("configuration must be a mapping")
        if any(k not in ("groups", "directories") for k in config):
            raise ValueError("unknown configuration field; expected groups or directories")
        fields = {k: copy.deepcopy(config.get(k, [])) for k in ("groups", "directories")}
        return await self._request("configure", fields)

    async def sample(self, *, include_disk=False, include_threads=False):
        return await self._request("sample", {"include_disk": include_disk, "include_threads": include_threads})

    async def scan_disk(self, *, names=None):
        if names is None:
            return await self._request("scan_disk", {})
        if not isinstance(names, (list, tuple)):
            raise TypeError("names must be a sequence of directory names")
        return await self._request("scan_disk", {"names": list(names)})

    async def close(self):
        # A cancelled waiter must not cancel shutdown or make repeated close()
        # return before the original child has actually been cleaned up.
        if self._close_task is None:
            self._close_task = asyncio.create_task(self._close())
        await asyncio.shield(self._close_task)

    async def _close(self):
        async with self._lock:
            self._closed = True
            try:
                if self._proc is not None:
                    await self._exchange("shutdown", {})
            except (RemoteError, TransportError):
                pass
            finally:
                await self._dispose(graceful=True)
