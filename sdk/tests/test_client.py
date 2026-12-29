import asyncio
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

    async def test_missing_executable(self):
        async with MonitorClient(str(HERE / "not-a-sidecar.exe")) as m:
            with self.assertRaises(TransportError):
                await m.hello()


if __name__ == "__main__":
    unittest.main()
