// Backend-to-UI contract smoke: reads only this process and this fixture directory.
import assert from 'node:assert/strict';
import { fileURLToPath } from 'node:url';
import { resolve } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { MonitorClient } from '../clients/node/monitor-client.mjs';
import { normalizeSample, processRows, threadRows, directoryRows, trendSeries, formatBytes } from './lib/index.mjs';
if(process.argv.length!==3) throw Error('Usage: node frontend/live-example.mjs <path-to-sidecar.exe>');
const m=new MonitorClient(resolve(process.argv[2]));
try {
  await m.hello();
  await m.configure({groups:[{name:'self',pids:[process.pid],include_descendants:false}],
    directories:[{name:'fixture',path:fileURLToPath(new URL('./lib/',import.meta.url))}]});
  const a=normalizeSample(await m.sample({include_threads:true,include_disk:true}));
  await sleep(400);
  const b=normalizeSample(await m.sample({include_threads:true,include_disk:true}));
  const p=processRows(b,{group:'self'})[0];assert.equal(p.pid,process.pid);
  assert.match(p.created_100ns,/^\d+$/);assert.ok(p.rss_bytes>0);
  assert.notEqual(p.cpu_single_percent,null);
  assert.equal(processRows(a)[0].cpu_single_percent,null);
  const ts=threadRows(b);assert.ok(ts.some(x=>x.members.some(t=>t.tid>0 && t.created_100ns)));
  const d=directoryRows(b)[0];assert.equal(d.name,'fixture');assert.ok(d.files>=2 && d.bytes>0);
  const points=trendSeries([a,b],{range:'1h',value:s=>s.host.cpu_percent});assert.equal(points[0].y,null);
  console.log('PASS: pid=%d, threads=%d, RSS=%s, files=%d, trend-points=%d',p.pid,ts.length,formatBytes(p.rss_bytes),d.files,points.length);
} finally {await m.close();}
