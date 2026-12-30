import asyncio
import json
from pathlib import Path
import sys
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "python"))
from monitor_client import MonitorClient, RemoteError, TransportError


class SdkTests(unittest.IsolatedAsyncioTestCase):
    def client(self, mode="ok", extra=(), **kwargs):
        return MonitorClient(sys.executable, [str(HERE / "fake_sidecar.py"), mode, *extra], **kwargs)

    async def test_roundtrip_serial_concurrency_shutdown(self):
        with tempfile.TemporaryDirectory() as folder:
            marker = Path(folder) / "marker"
            async with self.client(extra=[str(marker)]) as m:
                h = await m.hello()
                cfg = {"groups": [{"name": "中文", "pids": [88], "include_descendants": False}],
                       "directories": [{"name": "runtime", "path": "has space"}]}
                await m.configure(cfg)
                with self.assertRaises(RemoteError):
                    await m.configure({"groups": [{"name": "reject"}]})
                values = await asyncio.gather(*(m.sample(include_threads=True) for _ in range(8)))
                self.assertEqual(len({v["id"] for v in values}), 8)
                self.assertTrue(all(v["config"] == cfg and v["pid"] == h["pid"]
                                    and v["include_threads"] and not v["include_disk"] for v in values))
            self.assertTrue(marker.with_suffix(".closed").is_file())
            await m.close()
            with self.assertRaises(RuntimeError):
                await m.sample()

    async def test_protocol_limit_and_timeout(self):
        for mode in ("bad-id", "wrong-version", "hang", "oversize"):
            async with self.client(mode, timeout=.25 if mode == "hang" else 4) as m:
                with self.subTest(mode=mode), self.assertRaises(TransportError):
                    await m.sample()

    async def test_restart_replays_original_config_and_backs_off(self):
        with tempfile.TemporaryDirectory() as folder:
            marker = Path(folder) / "marker"
            async with self.client("crash-once", [str(marker)], backoff=.8) as m:
                cfg = {"groups": [{"name": "kept", "pids": [5], "include_descendants": True}]}
                old_pid = (await m.configure(cfg))["pid"]
                cfg["groups"].clear()
                with self.assertRaises(TransportError):
                    await m.sample()
                with self.assertRaisesRegex(TransportError, "cooling down"):
                    await m.sample()
                await asyncio.sleep(.85)
                fresh = await m.sample(include_disk=True)
                self.assertEqual(fresh["config"]["groups"][0]["name"], "kept")
                self.assertNotEqual(fresh["pid"], old_pid)
                self.assertTrue(fresh["include_disk"])

    async def test_repair_stale_config_after_crash(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            marker = root / "marker"
            old = root / "old"
            old.mkdir()
            async with self.client("stale-config", [str(marker)], backoff=0) as m:
                await m.configure({"directories": [{"name": "old", "path": str(old)}]})
                with self.assertRaises(TransportError):
                    await m.sample()
                old.rmdir()
                # An explicit attempt must reach the child even when replay could never succeed.
                with self.assertRaisesRegex(RemoteError, "directory missing"):
                    await m.configure({"directories": [{"name": "bad", "path": str(root / "missing")}]})
                # Failed replacement must not let a sample leak from an unconfigured child.
                with self.assertRaisesRegex(TransportError, "restore last accepted configuration"):
                    await m.sample()
                cfg = {"groups": [], "directories": [{"name": "valid", "path": str(root)}]}
                await m.configure(cfg)
                value = await m.sample(include_disk=True)
                self.assertEqual(value["config"], cfg)

    async def test_invalid_config_does_not_clear_last_good_or_replay(self):
        with tempfile.TemporaryDirectory() as folder:
            marker = Path(folder) / "marker"
            async with self.client("crash-once", [str(marker)], backoff=0) as m:
                config = {"groups": [{"name": "kept", "pids": [5]}], "directories": []}
                await m.configure(config)
                with self.assertRaisesRegex(ValueError, "unknown configuration field"):
                    await m.configure({"group": []})
                with self.assertRaises(TypeError):
                    await m.configure([])
                with self.assertRaises(TransportError):
                    await m.sample()
                # A typo must not start an unconfigured child after a crash either.
                with self.assertRaisesRegex(ValueError, "unknown configuration field"):
                    await m.configure({"directory": []})
                self.assertEqual((await m.sample())["config"], config)
                # Explicitly empty remains a valid replacement.
                await m.configure({})
                self.assertEqual((await m.sample())["config"], {"groups": [], "directories": []})

    async def test_request_content_limit_counts_utf8_not_delimiter(self):
        config = {"groups": [{"name": "\u6d4b" * 10000}], "directories": []}
        frame = {**config, "v": 2, "id": "1", "op": "configure"}
        base = len(json.dumps(frame, ensure_ascii=False, separators=(",", ":")).encode("utf-8"))
        config["groups"][0]["name"] += "x" * (65536 - base)
        async with self.client("request-limit") as m:
            reply = await m.configure(config)
            self.assertEqual(reply["request_bytes"], 65536)
            original = config["groups"][0]["name"]
            config["groups"][0]["name"] += "x"
            with self.assertRaisesRegex(ValueError, "request exceeds 64 KiB"):
                await m.configure(config)
            self.assertEqual((await m.sample())["config"]["groups"][0]["name"], original)

    async def test_exact_limit_config_can_replay_after_sequence_grows(self):
        config = {"groups": [{"name": "\u6d4b" * 10000}], "directories": []}
        frame = {**config, "v": 2, "id": "1", "op": "configure"}
        base = len(json.dumps(frame, ensure_ascii=False, separators=(",", ":")).encode("utf-8"))
        config["groups"][0]["name"] += "x" * (65536 - base)
        with tempfile.TemporaryDirectory() as folder:
            async with self.client("request-limit-crash-once", [str(Path(folder) / "marker")],
                                   backoff=0) as m:
                self.assertEqual((await m.configure(config))["request_bytes"], 65536)
                for _ in range(8):
                    await m.hello()
                with self.assertRaises(TransportError):
                    await m.sample()
                self.assertEqual((await m.sample())["config"], config)

    async def test_response_limit_includes_lf(self):
        async with self.client("response-limit") as m:
            data = await m.sample()
            frame = {"v": 2, "id": "1", "ok": True, "data": data}
            self.assertEqual(len(json.dumps(frame, separators=(",", ":")).encode("utf-8")) + 1,
                             8 * 1024 * 1024)
        async with self.client("response-limit-plus-one") as m:
            with self.assertRaises(TransportError):
                await m.sample()

    async def test_cancelled_close_keeps_reaping_and_second_close_waits(self):
        m = self.client("slow-close")
        proc = None
        first = None
        try:
            await m.hello()
            proc = m._proc
            first = asyncio.create_task(m.close())
            async with asyncio.timeout(3):
                while m._proc is not None:
                    await asyncio.sleep(.005)
            self.assertIsNone(proc.returncode)
            first.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await first
            second = asyncio.create_task(m.close())
            third = asyncio.create_task(m.close())
            await asyncio.wait_for(asyncio.gather(second, third), 4)
            self.assertIsNotNone(proc.returncode)
            await m.close()
            with self.assertRaises(RuntimeError):
                await m.hello()
        finally:
            if first is not None and not first.done():
                first.cancel()
                await asyncio.gather(first, return_exceptions=True)
            await m.close()
            # Keep the test safe even if it is run against a regressed SDK.
            if proc is not None and proc.returncode is None:
                proc.kill()
                await proc.wait()

    async def test_scan_disk_options_and_roundtrip(self):
        async with self.client("ok") as m:
            with self.assertRaises(TypeError):
                await m.scan_disk(names="logs")
            all_scan = await m.scan_disk()
            self.assertEqual(all_scan["op"], "scan_disk")
            self.assertIsNone(all_scan["names"])
            named = await m.scan_disk(names=["logs", "data"])
            self.assertEqual(named["op"], "scan_disk")
            self.assertEqual(named["names"], ["logs", "data"])

    async def test_missing_executable(self):
        async with MonitorClient(str(HERE / "not-a-sidecar.exe")) as m:
            with self.assertRaises(TransportError):
                await m.hello()


if __name__ == "__main__":
    unittest.main()
