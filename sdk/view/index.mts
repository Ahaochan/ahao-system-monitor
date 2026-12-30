/** Presentation primitives for monitor protocol v2. No timers, transport, DOM or storage. */
export type Metric = number | null;
export interface HostSample {
  issues: string[];
  cpu_percent: Metric;
  memory_total_bytes: Metric;
  memory_available_bytes: Metric;
}
export interface ThreadSample {
  issues: string[];
  created_100ns: string | null;
  tid: number;
  name: string | null;
  cpu_single_percent: Metric;
  cpu_machine_percent: Metric;
  cpu_time_ms: Metric;
}
export interface ProcessSample {
  pid: number;
  ppid: number | null;
  cpu_time_ms: Metric;
  name: string | null;
  groups: string[];
  created_100ns: string | null;
  cpu_single_percent: Metric;
  cpu_machine_percent: Metric;
  rss_bytes: Metric;
  uss_bytes: Metric;
  private_commit_bytes: Metric;
  threads: ThreadSample[];
  issues: string[];
}
export type DirectoryStatus = 'scanning' | 'ready' | 'partial' | 'error';
export interface DirectorySample {
  name: string;
  path: string;
  status: DirectoryStatus;
  scanning: boolean;
  scanned_at_ms: Metric;
  bytes: Metric;
  files: Metric;
  partial: boolean;
  volume_total_bytes: Metric;
  volume_available_bytes: Metric;
  issues: string[];
}
export interface Sample {
  timestamp_ms: number;
  logical_cores: Metric;
  host: HostSample;
  processes: ProcessSample[];
  directories: DirectorySample[];
  issues: string[];
}
const rec = (v:unknown): Record<string,unknown> => {
  if (!v || typeof v !== 'object' || Array.isArray(v)) throw new TypeError('Expected object');
  return v as Record<string,unknown>;
};
const list = (v:unknown):unknown[] => {
  if (!Array.isArray(v)) throw new TypeError('Expected array');
  return v;
};
const string = (v:unknown):string => {
  if(typeof v !== 'string') throw new TypeError('Expected string');
  return v;
};
const strings = (v:unknown) => list(v).map(string);
const maybeText = (v:unknown) => v === null || v === undefined ? null : string(v);
const number = (v:unknown):number => {
  if(typeof v !== 'number' || !Number.isFinite(v) || v < 0) throw new TypeError('Expected nonnegative finite number');
  return v;
};
const integer = (v:unknown):number => {
  const n = number(v);
  if(!Number.isSafeInteger(n)) throw new TypeError('Expected safe integer');
  return n;
};
const metric = (v:unknown):Metric => v === undefined || v === null ? null : number(v);
const idMetric = (v:unknown):Metric => v === undefined || v === null ? null : integer(v);
function parseThread(v:unknown):ThreadSample {
  const t = rec(v);
  return {tid:integer(t.tid),created_100ns:maybeText(t.created_100ns),issues:strings(t.issues??[]),name:maybeText(t.name),cpu_single_percent:metric(t.cpu_single_percent),
    cpu_machine_percent:metric(t.cpu_machine_percent),cpu_time_ms:metric(t.cpu_time_ms)};
}
function parseProcess(v:unknown):ProcessSample {
  const p=rec(v);
  return {pid:integer(p.pid),cpu_time_ms:metric(p.cpu_time_ms),ppid:idMetric(p.ppid),name:maybeText(p.name),groups:strings(p.groups),created_100ns:maybeText(p.created_100ns),
    cpu_single_percent:metric(p.cpu_single_percent),cpu_machine_percent:metric(p.cpu_machine_percent),rss_bytes:metric(p.rss_bytes),
    uss_bytes:metric(p.uss_bytes),private_commit_bytes:metric(p.private_commit_bytes),threads:list(p.threads).map(parseThread),issues:strings(p.issues)};
}
const DIRECTORY_STATUSES = new Set<DirectoryStatus>(['scanning', 'ready', 'partial', 'error']);
function parseDirectory(v:unknown):DirectorySample {
  const d=rec(v);
  const status=string(d.status) as DirectoryStatus;
  if(!DIRECTORY_STATUSES.has(status)) throw new TypeError('Expected valid directory status');
  if(typeof d.scanning !== 'boolean') throw new TypeError('Expected scanning flag');
  if(typeof d.partial !== 'boolean') throw new TypeError('Expected partial flag');
  return {name:string(d.name),path:string(d.path),status,scanning:d.scanning,scanned_at_ms:idMetric(d.scanned_at_ms),
    bytes:metric(d.bytes),files:idMetric(d.files),partial:d.partial,
    volume_total_bytes:metric(d.volume_total_bytes),volume_available_bytes:metric(d.volume_available_bytes),issues:strings(d.issues)};
}
/** Accepts only a v2 sample success envelope, never silently turns a failure into an empty screen. */
export function decodeSample(wire:unknown):Sample {
  const r=rec(wire);
  if(r.v!==2 || typeof r.id!=='string') throw new TypeError('Unsupported protocol envelope');
  if(r.ok!==true) {
    const e=rec(r.error);
    throw new Error([e.code,e.message].filter(x=>typeof x==='string').join(': ') || 'Sidecar error');
  }
  return normalizeSample(r.data);
}
export function normalizeSample(raw:unknown):Sample {
  const s=rec(raw), h=rec(s.host);
  return {timestamp_ms:integer(s.timestamp_ms), logical_cores:idMetric(s.logical_cores),
    host:{issues:strings(h.issues??[]),cpu_percent:metric(h.cpu_percent),memory_total_bytes:metric(h.memory_total_bytes),memory_available_bytes:metric(h.memory_available_bytes)},
    processes:list(s.processes).map(parseProcess),directories:list(s.directories).map(parseDirectory),issues:strings(s.issues)};
}
export type CpuBasis='single'|'machine';
export interface RowFilter { group?:string; search?:string; cpuBasis?:CpuBasis; }
const pctKey=(b:CpuBasis='single')=> b==='machine'?'cpu_machine_percent':'cpu_single_percent';
const matches=(values:(number|string|null)[], q?:string)=>!q?.trim() || values.some(v=>v!==null && String(v).toLowerCase().includes(q.trim().toLowerCase()));
const desc=(a:Metric,b:Metric)=>a===null ? b===null?0:1 : b===null ? -1 : b-a;
const inScope=(p:ProcessSample,group?:string)=>group===undefined || p.groups.includes(group);
// New v1 collectors publish stable scope flags. Also recognize explicit legacy v1
// omissions, so a newer view cannot silently present old partial data as complete.
const processScopeComplete=(s:Sample,ps:readonly ProcessSample[])=>ps.length>0 &&
  !s.issues.some(x=>x==='process_scope_partial'||x==='process_scope_work_limit'||x==='process_snapshot_limit'||
    x.startsWith('snapshot:')||x.startsWith('process_snapshot:')||x.startsWith('descendant_')) &&
  ps.every(p=>p.created_100ns!==null && !p.issues.includes('process_snapshot_missing'));
const threadScopePartial=(s:Sample,ps:readonly ProcessSample[])=>s.issues.some(x=>
  x==='thread_scope_partial'||x==='thread_snapshot_limit'||x.startsWith('thread_snapshot:')) ||
  ps.some(p=>(p.issues.includes('threads:work_limit')||p.issues.includes('threads:snapshot_missing'))||p.threads.some(t=>t.created_100ns===null));
export interface ProcessOptions extends RowFilter {sort?:'cpu'|'rss'|'uss'|'pid'}
export function processRows(s:Sample,o:ProcessOptions={}):ProcessSample[] {
  const key=pctKey(o.cpuBasis);
  return s.processes.filter(p=>inScope(p,o.group) && matches([p.pid,p.name,...p.groups],o.search)).sort((a,b)=>{
    const field=o.sort==='rss'?'rss_bytes':o.sort==='uss'?'uss_bytes':key;
    return (o.sort==='pid'?0:desc(a[field],b[field])) || a.pid-b.pid;
  });
}
export interface ThreadOptions extends RowFilter {
  mergeSameName?:boolean;hideIdle?:boolean;idleThreshold?:number;idleMachineThreshold?:number;
  /** Request context from the host; an empty v1 thread array does not prove collection. */
  threadsCollected?:boolean;
}
export interface ThreadRow {
  key:string; pid:number; processName:string|null; name:string|null; tids:number[]; members:ThreadSample[];
  cpuPercent:Metric; cpuSinglePercent:Metric; cpuMachinePercent:Metric; cpuTimeMs:Metric;
}
const sum=(arr:Metric[]):Metric=>arr.length && arr.every(n=>n!==null) ? (arr as number[]).reduce((a,b)=>a+b,0):null;
/** Same-name grouping never crosses processes. Unknown names are deliberately not grouped. */
export function threadSummary(s:Sample,o:ThreadOptions={}):{rows:ThreadRow[];totalCount:number;hiddenIdleCount:number;scopeComplete:boolean} {
  const rows:ThreadRow[]=[], threshold=number(o.idleThreshold??0.1), machineThreshold=number(o.idleMachineThreshold??0.05);
  const ps=s.processes.filter(p=>inScope(p,o.group));
  // These counts are observed, before search/idle filtering, not guaranteed system totals.
  const threadsCollected=o.threadsCollected??ps.some(p=>p.threads.length>0);
  const scopeComplete=threadsCollected && processScopeComplete(s,ps) && !threadScopePartial(s,ps);
  let totalCount=0,hiddenIdleCount=0;
  for(const p of ps) {
    const pools=new Map<string,ThreadSample[]>();
    for(const t of p.threads) {
      totalCount++;
      const base=t.name?.trim().replace(/_(\d+)$/,'');
      const k=o.mergeSameName && base ? 'name:'+base : 'tid:'+t.tid;
      const pool=pools.get(k); if(pool) pool.push(t); else pools.set(k,[t]);
    }
    for(const [k,ts] of pools) {
      const single=sum(ts.map(t=>t.cpu_single_percent)), machine=sum(ts.map(t=>t.cpu_machine_percent));
      const cpu=o.cpuBasis==='machine'?machine:single;
      const tids=ts.map(t=>t.tid).sort((a,b)=>a-b);
      if(!matches([p.pid,p.name,...ts.map(t=>t.name),...tids],o.search)) continue;
      if(o.hideIdle && single!==null && single<threshold && (machine===null || machine<machineThreshold)){hiddenIdleCount+=tids.length;continue;}
      rows.push({key:JSON.stringify([p.pid,p.created_100ns,k,k.startsWith('tid:')?ts[0]!.created_100ns:null]),members:[...ts].sort((a,b)=>a.tid-b.tid),pid:p.pid,processName:p.name,name:ts.length>1 && k.startsWith('name:')?k.slice(5):ts[0]!.name,tids,
        cpuPercent:cpu,cpuSinglePercent:single,cpuMachinePercent:machine,cpuTimeMs:sum(ts.map(t=>t.cpu_time_ms))});
    }
  }
  rows.sort((a,b)=>desc(a.cpuPercent,b.cpuPercent)||a.pid-b.pid||a.tids[0]!-b.tids[0]!);
  return {rows,totalCount,hiddenIdleCount,scopeComplete};
}
export function threadRows(s:Sample,o:ThreadOptions={}):ThreadRow[] {return threadSummary(s,o).rows;}
export function directoryRows(s:Sample):DirectorySample[] {
  return [...s.directories].sort((a,b)=>desc(a.bytes,b.bytes)||a.name.localeCompare(b.name));
}
export function formatPercent(value:Metric, digits=1):string {
  return value===null?'\u2014':value.toFixed(digits)+'%';
}
function byteLabel(value:Metric,lowerBound=false):string {
  if(value===null) return '\u2014';
  let n=number(value),i=0;const units=['B','KiB','MiB','GiB','TiB','PiB'];
  while(n>=1024 && i<units.length-1){n/=1024; i++;}
  if(lowerBound && i>0) {
    const tenths=Math.floor(n*10);
    // Correct a floating-point rounding-up at a decimal boundary, if any.
    n=tenths/10>n?(tenths-1)/10:tenths/10;
  }
  return (i===0?String(n):n.toFixed(1))+' '+units[i];
}
export function formatBytes(value:Metric):string { return byteLabel(value); }
export function directorySize(d:Pick<DirectorySample,'bytes'|'partial'>):string {
  return d.bytes===null?'\u2014':(d.partial?'\u2265 ':'')+byteLabel(d.bytes,d.partial);
}
export function hostUsedMemory(s:Sample):Metric {
  const {memory_total_bytes:t,memory_available_bytes:a}=s.host;
  return t===null || a===null || a>t?null:t-a;
}
/** Scope completeness describes member coverage, not availability of every metric.
 * Counts are observed; partial scopes do not expose deceptively complete totals. */
export function groupUsage(s:Sample,group:string):{processCount:number;scopeComplete:boolean;cpuSinglePercent:Metric;cpuMachinePercent:Metric;summedRssBytes:Metric;summedUssBytes:Metric} {
  const ps=s.processes.filter(p=>inScope(p,group)), scopeComplete=processScopeComplete(s,ps);
  return {processCount:ps.length,scopeComplete,cpuSinglePercent:scopeComplete?sum(ps.map(p=>p.cpu_single_percent)):null,
    cpuMachinePercent:scopeComplete?sum(ps.map(p=>p.cpu_machine_percent)):null,
    summedRssBytes:scopeComplete?sum(ps.map(p=>p.rss_bytes)):null,
    summedUssBytes:scopeComplete?sum(ps.map(p=>p.uss_bytes)):null};
}
export const RANGE_MS=Object.freeze({'1h':3600000,'24h':86400000,'7d':604800000});
export interface SeriesOptions {
  range:keyof typeof RANGE_MS;maxGapMs:number;endMs?:number;value:(s:Sample)=>Metric;
  /** Host-owned acquisition metadata: false means the metric was not requested in this frame.
   * Do not omit attempted-but-missing measurements: return null from value for those. */
  isCollected?:(s:Sample)=>boolean;
}
export interface Point {x:number;y:Metric}
/** Unsorted samples accepted; last collected duplicate timestamp wins. Long gaps get a null break, never a fabricated value. */
export function chartSeries(samples:readonly Sample[],o:SeriesOptions):Point[] {
  if(!Number.isFinite(o.maxGapMs)||o.maxGapMs<=0) throw new RangeError('maxGapMs must be positive');
  const end=o.endMs??samples.reduce((max,s)=>Math.max(max,s.timestamp_ms),0);
  const start=end-RANGE_MS[o.range],byTime=new Map<number,Sample>();
  for(const s of samples) if(s.timestamp_ms>=start && s.timestamp_ms<=end && (o.isCollected===undefined||o.isCollected(s))) byTime.set(s.timestamp_ms,s);
  const points:Point[]=[];let previous:number|undefined;
  for(const [x,s] of [...byTime].sort(([a],[b])=>a-b)) {
    if(previous!==undefined && x-previous>o.maxGapMs) points.push({x:previous+(x-previous)/2,y:null});
    points.push({x,y:metric(o.value(s))});previous=x;
  }
  return points;
}
export const STEP_MS=Object.freeze({'1h':15000,'24h':180000,'7d':1200000});
export interface TrendOptions extends Omit<SeriesOptions,'maxGapMs'> {
  /** Actual expected measurement cadence, independent of chart bucket size.
   * Defaults to bucket size to preserve the original gap threshold. */
  sampleIntervalMs?:number;
}
/** Peak-preserving downsampling. Each contiguous, non-null bucket uses its latest actual timestamp.
 * Actual missing measurements and gaps remain line breaks; consecutive nulls collapse to their boundaries.
 * An explicitly supplied cadence defines gaps greater than 2.5 times that cadence, not the bucket size. */
export function trendSeries(samples:readonly Sample[],o:TrendOptions):Point[] {
  const step=STEP_MS[o.range],interval=o.sampleIntervalMs??step;
  if(!Number.isFinite(interval)||interval<=0) throw new RangeError('sampleIntervalMs must be positive and finite');
  const input=chartSeries(samples,{...o,maxGapMs:interval*2.5}),out:Point[]=[];
  let active:Point|null=null,bucket:number|null=null,firstNull:Point|null=null,lastNull:Point|null=null;
  const flush=()=>{if(active!==null) out.push(active);active=null;bucket=null;};
  const flushNulls=()=>{
    if(firstNull!==null) out.push(firstNull);
    if(lastNull!==null && lastNull!==firstNull) out.push(lastNull);
    firstNull=lastNull=null;
  };
  for(const p of input){
    if(p.y===null){flush();firstNull??=p;lastNull=p;continue;}
    flushNulls();
    const k=Math.floor(p.x/step);
    if(bucket!==k) flush();
    active={x:p.x,y:active===null?p.y:Math.max(active.y!,p.y)};bucket=k;
  }
  flush();flushNulls();return out;
}