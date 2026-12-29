import { MonitorClient } from "./monitor-client.mjs";
import { setTimeout as sleep } from "node:timers/promises";

if (process.argv.length !== 3) throw Error("usage: node example.mjs <sidecar-executable>");
if (process.env.AHAO_MONITOR_VERIFY_HOST_PID === "1")
  console.error("ahao-monitor-host-pid:" + process.pid);
const m = new MonitorClient(process.argv[2]);
try {
  console.log(JSON.stringify(await m.hello()));
  await m.configure({ groups: [{ name: "node-host", pids: [process.pid], include_descendants: false }], directories: [] });
  console.log(JSON.stringify(await m.sample({ include_threads: true })));
  await sleep(1000);
  console.log(JSON.stringify(await m.sample({ include_threads: true })));
} finally { await m.close(); }
