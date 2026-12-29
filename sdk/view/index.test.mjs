import test from 'node:test';
import assert from 'node:assert/strict';
import {decodeSample,normalizeSample,processRows,threadRows,threadSummary,groupUsage,hostUsedMemory,
  formatPercent,formatBytes,directoryRows,directorySize,chartSeries,trendSeries} from './lib/index.mjs';
const thread=(tid,name,core,machine)=>({tid,name,cpu_single_percent:core,cpu_machine_percent:machine,cpu_time_ms:4});
const proc=(pid,groups,cpu,threads=[])=>({pid,ppid:1,name:'worker',groups,created_100ns:'134000000000000000',
  cpu_single_percent:cpu,cpu_machine_percent:cpu===null?null:cpu/8,rss_bytes:1024,uss_bytes:512,private_commit_bytes:null,threads,issues:[]});
const disk=(name,bytes,partial=false)=>({name,path:name,bytes,files:bytes===null?null:2,partial,volume_total_bytes:null,volume_available_bytes:null,issues:[]});
const raw={timestamp_ms:1700000000000,logical_cores:8,host:{cpu_percent:null,memory_total_bytes:8192,memory_available_bytes:6144},
  processes:[proc(10,['a','b'],null,[thread(12,'main',null,null)]),
    proc(9,['a'],150,[thread(13,'Worker_1',30,3.75),thread(14,'Worker_2',40,5),thread(15,'other',0.025,0.01),
      thread(16,null,null,null),thread(17,null,0.02,0.01),thread(18,'exact',0.1,0.01)])],
  directories:[disk('inaccessible',null,true),disk('a',2048,true),disk('b',0)],issues:[]};
const s=decodeSample({v:1,id:'unit',ok:true,data:raw});
test('v1 decode preserves warmup/null, precision and units',()=>{
  assert.equal(s.host.cpu_percent,null); assert.equal(s.processes[0].created_100ns,'134000000000000000');
  assert.equal(s.processes[1].cpu_single_percent,150); assert.equal(hostUsedMemory(s),2048);
  assert.equal(hostUsedMemory({...s,host:{...s.host,memory_available_bytes:null}}),null);
});
test('bad version, failure envelope and malformed metrics are not empty successes',()=>{
  assert.throws(()=>decodeSample({v:2,id:'x',ok:true,data:raw}));
  assert.throws(()=>decodeSample({v:1,id:'x',ok:false,error:{code:'not_ready',message:'test'}}),/not_ready/);
  assert.throws(()=>normalizeSample({...raw,host:{cpu_percent:'20'}}));
  assert.throws(()=>normalizeSample({...raw,processes:false}));
});
test('stable process ranking and named scopes leave wire order intact',()=>{
  assert.deepEqual(processRows(s).map(x=>x.pid),[9,10]);
  assert.deepEqual(s.processes.map(x=>x.pid),[10,9]);
  assert.deepEqual(processRows(s,{group:'b',search:'10'}).map(x=>x.pid),[10]);
  assert.equal(groupUsage(s,'missing').cpuSinglePercent,null);
  assert.equal(groupUsage(s,'a').cpuSinglePercent,null);
  assert.equal(groupUsage(s,'a').summedRssBytes,2048);
});
test('thread pool preserves TIDs, search works by member ID/name, unknown threads stay separate',()=>{
  const o={mergeSameName:true,group:'a'};const pool=threadRows(s,{...o,search:'14'})[0];
  assert.deepEqual(pool.tids,[13,14]);assert.equal(pool.name,'Worker');assert.equal(pool.cpuPercent,70);
  assert.equal(threadRows(s,{...o,search:'Worker_2'}).length,1);
  assert.equal(threadRows(s,o).filter(x=>x.name===null).length,2);
  assert.equal(threadRows(s,{...o,cpuBasis:'machine',search:'14'})[0].cpuPercent,8.75);
});
test('pool never merges across PID or unknown metric, never invents 0',()=>{
  const m={...s,processes:[proc(3,['x'],null,[thread(7,'same',null,1),thread(8,'same',0.01,0.01)]),proc(4,['x'],null,[thread(9,'same',1,0.1)])]};
  assert.equal(threadRows(m,{mergeSameName:true}).length,2);
  assert.equal(threadRows(m,{mergeSameName:true,search:'7',hideIdle:true})[0].cpuPercent,null);
});
test('idle filter uses both actual CPU bases regardless of selected displayed basis',()=>{
  for(const cpuBasis of ['machine','single']){
    const r=threadSummary(s,{mergeSameName:true,hideIdle:true,cpuBasis});assert.equal(r.totalCount,7);assert.equal(r.hiddenIdleCount,2);
    assert.ok(r.rows.some(x=>x.tids.includes(18)));assert.ok(r.rows.some(x=>x.tids.includes(16)));
    assert.ok(!r.rows.some(x=>x.tids.includes(15)));
  }
  const m={...s,processes:[proc(4,['a'],1,[thread(10,'x',0.08,0.05)])]};
  assert.equal(threadRows(m,{hideIdle:true}).length,1);
});
test('disk view renders lower bound/unknowns vs zero, no removal operations',()=>{
  assert.deepEqual(directoryRows(s).map(x=>x.name),['a','b','inaccessible']);
  assert.equal(directorySize(s.directories[1]),'≥ 2.0 KiB');assert.equal(directorySize(s.directories[0]),'—');
  assert.equal(formatBytes(0),'0 B');assert.equal(formatPercent(null),'—');assert.equal(formatPercent(0),'0.0%');
});
const sample=(x,y)=>({...s,timestamp_ms:x,host:{...s.host,cpu_percent:y}});const value=p=>p.host.cpu_percent;
test('history is sorted and deduplicated; holes and explicit null break the line',()=>{
  const rows=[sample(9000,5),sample(1000,null),sample(1000,2),sample(2000,null)];
  assert.deepEqual(chartSeries(rows,{range:'1h',maxGapMs:2000,value}),[{x:1000,y:2},{x:2000,y:null},{x:5500,y:null},{x:9000,y:5}]);
  assert.throws(()=>chartSeries(rows,{range:'1h',maxGapMs:0,value}));
  assert.deepEqual(chartSeries(rows,{range:'1h',endMs:4000000,maxGapMs:15000,value}),[]);
});
test('1h/24h/7d peak buckets keep latest actual time and never cross null',()=>{
  for (const [range,step] of [['1h',15000],['24h',180000],['7d',1200000]]) {
    const rows=[sample(0,1),sample(2,20),sample(12,7),sample(13,null),sample(14,8),sample(5*step,3)];
    assert.deepEqual(trendSeries(rows,{range,value}),[{x:12,y:20},{x:13,y:null},{x:14,y:8},{x:(14+5*step)/2,y:null},{x:5*step,y:3}]);
  }
});
