import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtemp, rm, access, mkdir, rmdir } from "node:fs/promises";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { fileURLToPath } from "node:url";
import { setTimeout as sleep } from "node:timers/promises";
import { MonitorClient, RemoteError, TransportError } from "../node/monitor-client.mjs";

const fixture = fileURLToPath(new URL("./fake_sidecar.py", import.meta.url));
const python = process.env.PYTHON || (process.platform === "win32" ? "python" : "python3");
const client = (mode, args = [], options = {}) => new MonitorClient(python, [fixture, mode, ...args], options);
test("roundtrip, correlated serial calls, isolated remote error, orderly close", async () => {
  const dir = await mkdtemp(join(tmpdir(), "monitor-test-"));
  const marker = join(dir, "marker"), m = client("ok", [marker]);
  try {
    const h = await m.hello();
    const cfg = { groups: [{ name: "中文", pids: [4], include_descendants: false }],
                  directories: [{ name: "cache", path: "space here" }] };
    await m.configure(cfg);
    await assert.rejects(m.configure({ groups: [{ name: "reject" }] }), RemoteError);
    const snapshots = await Promise.all(Array.from({length: 8}, () => m.sample({ include_threads: true })));
    assert.equal(new Set(snapshots.map(s => s.id)).size, 8);
    for (const s of snapshots) {
      assert.deepEqual(s.config, cfg); assert.equal(s.pid, h.pid);
      assert.equal(s.include_threads, true); assert.equal(s.include_disk, false);
    }
    await m.close();
    await access(marker + ".closed");
    await assert.rejects(m.sample(), /closed/);
  } finally { await m.close(); await rm(dir, { recursive: true, force: true }); }
});
for (const mode of ["bad-id", "wrong-version", "hang", "oversize"]) {
  test("reject " + mode, async () => {
    const m = client(mode, [], { timeoutMs: mode === "hang" ? 250 : 4000 });
    try { await assert.rejects(m.sample(), TransportError); }
    finally { await m.close(); }
  });
}
test("child crash, cooldown, replay accepted config before next sample", async () => {
  const dir = await mkdtemp(join(tmpdir(), "monitor-test-")), m = client("crash-once", [join(dir, "marker")], { backoffMs: 800 });
  try {
    const cfg = { groups: [{ name: "kept", pids: [42], include_descendants: true }] };
    const old = await m.configure(cfg);
    cfg.groups.length = 0;
    await assert.rejects(m.sample(), TransportError);
    await assert.rejects(m.sample(), /cooling down/);
    await sleep(850);
    const fresh = await m.sample({ include_disk: true });
    assert.notEqual(fresh.pid, old.pid); assert.equal(fresh.include_disk, true);
    assert.equal(fresh.config.groups[0].name, "kept");
  } finally { await m.close(); await rm(dir, { recursive: true, force: true }); }
});
test("missing executable", async () => {
  const m = new MonitorClient(join(tmpdir(), "no-such-sidecar-impossible.exe"));
  try { await assert.rejects(m.hello(), TransportError); }
  finally { await m.close(); }
});

test("repair a formerly valid directory configuration after child crash", async () => {
  const dir = await mkdtemp(join(tmpdir(), "monitor-test-")), old = join(dir, "old");
  const m = client("stale-config", [join(dir, "marker")], { backoffMs: 0 });
  try {
    await mkdir(old);
    await m.configure({ directories: [{ name: "old", path: old }] });
    await assert.rejects(m.sample(), TransportError);
    await rmdir(old);
    await assert.rejects(m.configure({ directories: [{ name: "bad", path: join(dir, "missing") }] }), RemoteError);
    await assert.rejects(m.sample(), /restore last accepted configuration/);
    const cfg = { groups: [], directories: [{ name: "valid", path: dir }] };
    await m.configure(cfg);
    assert.deepEqual((await m.sample({ include_disk: true })).config, cfg);
  } finally { await m.close(); await rm(dir, { recursive: true, force: true }); }
});

test("invalid configuration does not clear last good or its replay", async () => {
  const dir = await mkdtemp(join(tmpdir(), "monitor-test-")), m = client("crash-once", [join(dir, "marker")], { backoffMs: 0 });
  try {
    const config = { groups: [{ name: "kept", pids: [5] }], directories: [] };
    await m.configure(config);
    await assert.rejects(m.configure({ group: [] }), /unknown configuration field/);
    await assert.rejects(m.configure([]), TypeError);
    await assert.rejects(m.sample(), TransportError);
    await assert.rejects(m.configure({ directory: [] }), /unknown configuration field/);
    assert.deepEqual((await m.sample()).config, config);
    await m.configure({});
    assert.deepEqual((await m.sample()).config, { groups: [], directories: [] });
  } finally { await m.close(); await rm(dir, { recursive: true, force: true }); }
});

test("request limit counts UTF-8 content excluding LF", async () => {
  const config = { groups: [{ name: "\u6d4b".repeat(10000) }], directories: [] };
  const base = Buffer.byteLength(JSON.stringify({ ...config, v: 2, id: "1", op: "configure" }));
  config.groups[0].name += "x".repeat(65536 - base);
  const m = client("request-limit");
  try {
    const reply = await m.configure(config);
    assert.equal(reply.request_bytes, 65536);
    const original = config.groups[0].name;
    config.groups[0].name += "x";
    await assert.rejects(m.configure(config), /request exceeds 64 KiB/);
    assert.equal((await m.sample()).config.groups[0].name, original);
  } finally { await m.close(); }
});

test("response limit includes LF", async () => {
  const m = client("response-limit"), oversized = client("response-limit-plus-one");
  try {
    const data = await m.sample();
    assert.equal(Buffer.byteLength(JSON.stringify({ v: 2, id: "1", ok: true, data })) + 1,
                 8 * 1024 * 1024);
    await assert.rejects(oversized.sample(), TransportError);
  } finally { await m.close(); await oversized.close(); }
});

test("exact limit configuration can replay after sequence grows", async () => {
  const config = { groups: [{ name: "\u6d4b".repeat(10000) }], directories: [] };
  const base = Buffer.byteLength(JSON.stringify({ ...config, v: 2, id: "1", op: "configure" }));
  config.groups[0].name += "x".repeat(65536 - base);
  const dir = await mkdtemp(join(tmpdir(), "monitor-test-"));
  const m = client("request-limit-crash-once", [join(dir, "marker")], { backoffMs: 0 });
  try {
    assert.equal((await m.configure(config)).request_bytes, 65536);
    for (let i = 0; i < 8; ++i) await m.hello();
    await assert.rejects(m.sample(), TransportError);
    assert.deepEqual((await m.sample()).config, config);
  } finally { await m.close(); await rm(dir, { recursive: true, force: true }); }
});

test("sample rejects misspelled options without sending a request", async () => {
  const m = client("ok");
  try {
    await assert.rejects(m.sample({ include_thread: true }), /unknown sample option/);
    await assert.rejects(m.sample({ include_disk: true, disk: false }), /unknown sample option/);
    await assert.rejects(m.sample([]), TypeError);
    await assert.rejects(m.sample(null), TypeError);
    const first = await m.sample({ include_disk: true, include_threads: true });
    assert.equal(first.id, "1");
    assert.equal(first.include_disk, true);
    assert.equal(first.include_threads, true);
    const second = await m.sample();
    assert.equal(second.id, "2");
    assert.equal(second.include_disk, false);
    assert.equal(second.include_threads, false);
  } finally { await m.close(); }
});

test("scanDisk validates options and sends scan_disk operation", async () => {
  const m = client("ok");
  try {
    await assert.rejects(m.scanDisk({ force: true }), /unknown scanDisk option/);
    await assert.rejects(m.scanDisk([]), TypeError);
    await assert.rejects(m.scanDisk(null), TypeError);
    await assert.rejects(m.scanDisk({ names: "logs" }), TypeError);
    const all = await m.scanDisk();
    assert.equal(all.op, "scan_disk");
    assert.equal(all.names, null);
    const named = await m.scanDisk({ names: ["logs", "data"] });
    assert.equal(named.op, "scan_disk");
    assert.deepEqual(named.names, ["logs", "data"]);
  } finally { await m.close(); }
});
