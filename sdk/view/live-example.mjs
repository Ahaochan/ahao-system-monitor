// Backend-to-UI contract smoke: reads only this process and this fixture directory.
import assert from 'node:assert/strict';
import { fileURLToPath } from 'node:url';
import { realpath } from 'node:fs/promises';
import { resolve } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { MonitorClient } from '../node/monitor-client.mjs';
import { normalizeSample, processRows, threadRows, directoryRows, trendSeries, formatBytes } from './lib/index.mjs';
if(process.argv.length!==3) throw Error('Usage: node sdk/view/live-example.mjs <path-to-sidecar>');
const m=new MonitorClient(resolve(process.argv[2]));
try {
  await m.hello();
  await m.configure({groups:[{name:'self',pids:[process.pid],include_descendants:false}],
    directories:[{name:'fixture',path:await realpath(fileURLToPath(new URL('./lib/',import.meta.url)))}]});
  const a=normalizeSample(await m.sample({include_threads:true,include_disk:true}));
  await sleep(400);
  let b=normalizeSample(await m.sample({include_threads:true,include_disk:true}));
  const deadline=Date.now()+3000;
  while(directoryRows(b)[0]?.status==='scanning' && Date.now()<deadline){
    await sleep(50);
    b=normalizeSample(await m.sample({include_threads:true,include_disk:true}));
  }
  const p=processRows(b,{group:'self'})[0];assert.equal(p.pid,process.pid);
  assert.match(p.created_100ns,/^\d+$/);assert.ok(p.rss_bytes>0);
  assert.notEqual(p.cpu_single_percent,null);
  assert.equal(processRows(a)[0].cpu_single_percent,null);
  const ts=threadRows(b);
  if (!ts.length) {
    assert.equal(process.platform,'darwin');
    assert.ok(b.issues.includes('thread_scope_partial'));
    assert.ok(p.issues.includes('thread_snapshot:macos_external_inspect_port_unavailable'));
  } else {
    assert.ok(ts.some(x=>x.members.some(t=>t.tid>0 && (t.created_100ns ||
      (process.platform==='darwin' && t.issues.includes('thread_created:unavailable_on_macos'))))));
  }
  const d=directoryRows(b)[0];assert.equal(d.name,'fixture');assert.equal(d.status,'ready');assert.equal(d.partial,false);assert.ok(d.files>=2 && d.bytes>0 && d.scanned_at_ms>0);
  const scanRes=await m.scanDisk({names:['fixture']});assert.equal(scanRes.queued,1);
  const points=trendSeries([a,b],{range:'1h',value:s=>s.host.cpu_percent});assert.equal(points[0].y,null);
  console.log('PASS: pid=%d, observed thread rows=%d, RSS=%s, files=%d, trend-points=%d',p.pid,ts.length,formatBytes(p.rss_bytes),d.files,points.length);
} finally {await m.close();}
