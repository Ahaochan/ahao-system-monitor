import test from 'node:test';
import assert from 'node:assert/strict';
import {decodeSample,normalizeSample,processRows,threadRows,threadSummary,groupUsage,hostUsedMemory,
  formatPercent,formatBytes,directoryRows,directorySize,chartSeries,trendSeries} from './lib/index.mjs';
const thread=(tid,name,core,machine)=>({tid,name,cpu_single_percent:core,cpu_machine_percent:machine,cpu_time_ms:4});
const proc=(pid,groups,cpu,threads=[])=>({pid,ppid:1,name:'worker',groups,created_100ns:'134000000000000000',
  cpu_single_percent:cpu,cpu_machine_percent:cpu===null?null:cpu/8,rss_bytes:1024,uss_bytes:512,private_commit_bytes:null,threads,issues:[]});
const disk=(name,bytes,partial=false,status=bytes===null?'error':partial?'partial':'ready',scanning=false,scanned_at_ms=status==='scanning'?null:1700000000000)=>({
  name,path:name,status,scanning,scanned_at_ms,bytes,files:bytes===null?null:2,partial,volume_total_bytes:null,volume_available_bytes:null,issues:[]
});
const raw={timestamp_ms:1700000000000,logical_cores:8,host:{cpu_percent:null,memory_total_bytes:8192,memory_available_bytes:6144},
  processes:[proc(10,['a','b'],null,[thread(12,'main',null,null)]),
    proc(9,['a'],150,[thread(13,'Worker_1',30,3.75),thread(14,'Worker_2',40,5),thread(15,'other',0.025,0.01),
      thread(16,null,null,null),thread(17,null,0.02,0.01),thread(18,'exact',0.1,0.01)])],
  directories:[disk('inaccessible',null,false,'error'),disk('a',2048,true,'partial'),disk('b',0,false,'ready'),disk('warming',null,false,'scanning',true,null)],issues:[]};
const s=decodeSample({v:2,id:'unit',ok:true,data:raw});
test('v2 decode preserves warmup/null, precision, directory status and units',()=>{
  assert.equal(s.host.cpu_percent,null); assert.equal(s.processes[0].created_100ns,'134000000000000000');
  assert.equal(s.processes[1].cpu_single_percent,150); assert.equal(hostUsedMemory(s),2048);
  assert.equal(hostUsedMemory({...s,host:{...s.host,memory_available_bytes:null}}),null);
  assert.equal(s.directories[3].status,'scanning');
  assert.equal(s.directories[3].scanning,true);
  assert.equal(s.directories[3].scanned_at_ms,null);
  assert.equal(s.directories[3].partial,false);
});
test('bad version, failure envelope and malformed metrics are not empty successes',()=>{
  assert.throws(()=>decodeSample({v:1,id:'x',ok:true,data:raw}));
  assert.throws(()=>decodeSample({v:2,id:'x',ok:false,error:{code:'not_ready',message:'test'}}),/not_ready/);
  assert.throws(()=>normalizeSample({...raw,host:{cpu_percent:'20'}}));
  assert.throws(()=>normalizeSample({...raw,processes:false}));
  assert.throws(()=>normalizeSample({...raw,directories:[{...disk('bad',0),status:'unknown'}]}));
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
  assert.deepEqual(directoryRows(s).map(x=>x.name),['a','b','inaccessible','warming']);
  assert.equal(directorySize(s.directories[1]),'≥ 2.0 KiB');assert.equal(directorySize(s.directories[0]),'—');
  assert.equal(directorySize(s.directories[3]),'—');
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

test('group totals require known member coverage, while missing metrics remain independent',()=>{
  assert.equal(groupUsage(s,'a').scopeComplete,true);
  assert.equal(groupUsage(s,'a').summedRssBytes,2048);
  assert.equal(groupUsage(s,'a').cpuSinglePercent,null); // one member warming up
  assert.equal(groupUsage(s,'unknown').scopeComplete,false);
  const complete={...s,processes:[proc(1,['a'],8),proc(2,['a'],16)]};
  assert.deepEqual(groupUsage(complete,'a'),{processCount:2,scopeComplete:true,cpuSinglePercent:24,
    cpuMachinePercent:3,summedRssBytes:2048,summedUssBytes:1024});
  for(const issue of ['process_scope_partial','process_scope_work_limit','process_snapshot_limit',
    'process_snapshot:win32_5','descendant_7:open:win32_5']){
    const g=groupUsage({...complete,issues:[issue]},'a');
    assert.deepEqual(g,{processCount:2,scopeComplete:false,cpuSinglePercent:null,
      cpuMachinePercent:null,summedRssBytes:null,summedUssBytes:null});
  }
  const unavailable={...complete,processes:[{...complete.processes[0],created_100ns:null}]};
  assert.equal(groupUsage(unavailable,'a').scopeComplete,false);
  assert.equal(groupUsage(unavailable,'a').summedRssBytes,null);
  // Thread-only incompleteness cannot invalidate complete process RSS/CPU.
  assert.equal(groupUsage({...complete,issues:['thread_scope_partial']},'a').summedRssBytes,2048);
});
test('thread counts distinguish observed coverage, an unrequested frame, and a partial scope',()=>{
  const complete=normalizeSample({...raw,processes:[proc(1,['a'],8,[
    {...thread(7,'worker',null,null),created_100ns:'134000000000000001'},
    {...thread(8,'worker',1,0.125),created_100ns:'134000000000000002'}
  ])]});
  const t=threadSummary(complete,{group:'a',threadsCollected:true,mergeSameName:true});
  assert.equal(t.scopeComplete,true);assert.equal(t.totalCount,2);assert.equal(t.rows[0].cpuPercent,null);
  assert.equal(threadSummary(complete).scopeComplete,true); // actual thread records establish collection
  for(const flag of ['process_scope_partial','thread_scope_partial','thread_snapshot_limit','thread_snapshot:win32_5']){
    const partial=threadSummary({...complete,issues:[flag]});
    assert.equal(partial.scopeComplete,false);assert.equal(partial.totalCount,2);assert.equal(partial.rows.length,2);
  }
  const limited={...complete,processes:[{...complete.processes[0],issues:['threads:work_limit']}]};
  assert.equal(threadSummary(limited,{threadsCollected:true}).scopeComplete,false);
  const empty={...complete,processes:[{...complete.processes[0],threads:[]}]};
  assert.equal(threadSummary(empty).scopeComplete,false);
  assert.equal(threadSummary(empty,{threadsCollected:false}).scopeComplete,false);
  assert.equal(threadSummary(empty,{threadsCollected:true}).scopeComplete,true);
  assert.equal(threadSummary(complete,{group:'unknown',threadsCollected:true}).scopeComplete,false);
});
test('partial directory labels never round a known byte lower bound upward',()=>{
  assert.equal(formatBytes(1076),'1.1 KiB');
  assert.equal(directorySize(disk('p',1076,true)),'≥ 1.0 KiB');
  assert.equal(directorySize(disk('p',1126,true)),'≥ 1.0 KiB');
  assert.equal(directorySize(disk('p',1127,true)),'≥ 1.1 KiB');
  assert.equal(directorySize(disk('p',1572863,true)),'≥ 1.4 MiB');
  assert.equal(directorySize(disk('p',1023,true)),'≥ 1023 B');
  assert.equal(directorySize(disk('p',0,true)),'≥ 0 B');
  assert.equal(directorySize(disk('p',null,true)),'—');
});
test('disk cadence is independent of bucket size; background frames are not disk measurements',()=>{
  const diskSamples=new Set(), rows=[];
  for(let i=0;i<=240;i++){
    // The host records which requests actually attempted the disk metric.
    const collected=i%20===0;
    const row={...sample(i*15000,42),directories:collected?[disk('logs',i+1)]:[]};
    if(collected) diskSamples.add(row);
    rows.push(row);
  }
  // A non-disk frame at the identical timestamp cannot replace an actual measurement.
  rows.push({...sample(300000,99),directories:[]});
  const diskValue=p=>p.directories.find(d=>d.name==='logs')?.bytes??null;
  const isCollected=p=>diskSamples.has(p);
  const series=trendSeries(rows,{range:'1h',sampleIntervalMs:300000,value:diskValue,isCollected});
  assert.equal(series.length,13);
  assert.ok(series.every((p,i)=>p.x===i*300000 && p.y===i*20+1));
  assert.deepEqual(chartSeries(rows,{range:'1h',maxGapMs:750000,value:diskValue,isCollected}),series);
});
test('actual missing measurements and expected-cadence outages still break trends',()=>{
  const o={range:'24h',sampleIntervalMs:15000,value};
  const points=trendSeries([sample(0,2),sample(15000,null),sample(30000,3),sample(90000,5)],o);
  assert.deepEqual(points,[{x:0,y:2},{x:15000,y:null},{x:30000,y:3},{x:60000,y:null},{x:90000,y:5}]);
  for(const interval of [0,-1,NaN,Infinity,Number.MAX_VALUE,'15000']){
    assert.throws(()=>trendSeries([],{...o,sampleIntervalMs:interval}),/sampleIntervalMs|maxGapMs/);
  }
});
test('seven days of consecutive missing measurements retain only gap boundaries',()=>{
  const interval=15000,count=7*24*60*60*1000/interval;
  const allMissing=Array.from({length:count},(_,i)=>sample(i*interval,null));
  const o={range:'7d',sampleIntervalMs:interval,value};
  assert.deepEqual(trendSeries(allMissing,o),[{x:0,y:null},{x:(count-1)*interval,y:null}]);
  const mixed=[sample(0,8),...allMissing.slice(1,-1),sample((count-1)*interval,9)];
  assert.deepEqual(trendSeries(mixed,o),[{x:0,y:8},{x:interval,y:null},
    {x:(count-2)*interval,y:null},{x:(count-1)*interval,y:9}]);
  // Disjoint null runs within one chart bucket must not merge across actual values.
  assert.deepEqual(trendSeries([sample(0,null),sample(1,null),sample(2,7),sample(3,null),sample(4,null),
    sample(5,9),sample(6,null)],o),
  [{x:0,y:null},{x:1,y:null},{x:2,y:7},{x:3,y:null},{x:4,y:null},{x:5,y:9},{x:6,y:null}]);
});
