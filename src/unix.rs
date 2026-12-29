//! Shared Unix collection, identity fencing, bounded scope and CPU baselines.
//! OS-specific acquisition lives in linux.rs/macos.rs; this module knows no
//! platform APIs, external programs, privileged operations or transport details.
use super::Config;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod platform;

const PROC_CAP: usize = 256;
const THREAD_CAP: usize = 4096;
const MAX_WORK: Duration = Duration::from_secs(3);
const MAX_SAFE_JSON_INT: u64 = (1 << 53) - 1;

/// identity is the platform's stable process start identity (not a wall-clock
/// sample time). It uses the same ordering/units for all processes on that OS.
/// created_100ns is the UTC FILETIME representation, if actually known.
#[derive(Clone, Debug)]
pub(crate) struct ProcessInfo {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
    pub identity: u64,
    pub created_100ns: Option<u64>,
    pub cpu_time_100ns: Option<u64>,
}
#[derive(Default)]
pub(crate) struct ProcessSnapshot {
    pub processes: Vec<ProcessInfo>,
    /// Nonempty issues mean the enumerated process scope may be incomplete.
    pub issues: Vec<String>,
}
#[derive(Default)]
pub(crate) struct MemoryInfo {
    pub rss_bytes: Option<u64>,
    pub private_commit_bytes: Option<u64>,
    pub uss_bytes: Option<u64>,
    pub issues: Vec<String>,
}
#[derive(Clone, Debug)]
pub(crate) struct ThreadInfo {
    pub tid: u64,
    pub name: Option<String>,
    /// A reliable thread lifetime identity; None means no CPU delta can
    /// safely be computed (counter regression alone cannot exclude TID reuse).
    pub identity: Option<u64>,
    pub created_100ns: Option<u64>,
    pub cpu_time_100ns: Option<u64>,
    pub sampled_at: Instant,
    pub issues: Vec<String>,
}
#[derive(Default)]
pub(crate) struct ThreadSnapshot {
    pub threads: Vec<ThreadInfo>,
    /// Nonempty issues signal incomplete enumeration, not missing individual
    /// metrics (those belong in ThreadInfo::issues).
    pub issues: Vec<String>,
}

trait Backend {
    fn cores(&self) -> u32;
    fn host_cpu(&mut self) -> Result<(u64, u64), String>;
    fn host_mem(&mut self) -> Result<(u64, u64), String>;
    fn snapshot(&mut self, deadline: Instant) -> Result<ProcessSnapshot, String>;
    fn process(&mut self, pid: u32) -> Result<ProcessInfo, String>;
    // These operations must reject data from another process lifetime,
    // checking the expected identity before and after acquisition as needed.
    fn memory(&mut self, pid: u32, identity: u64, deadline: Instant) -> MemoryInfo;
    fn threads(
        &mut self,
        pid: u32,
        identity: u64,
        limit: usize,
        deadline: Instant,
    ) -> Result<ThreadSnapshot, String>;
}
impl Backend for platform::Platform {
    fn cores(&self) -> u32 {
        platform::Platform::cores(self)
    }
    fn host_cpu(&mut self) -> Result<(u64, u64), String> {
        platform::Platform::host_cpu(self)
    }
    fn host_mem(&mut self) -> Result<(u64, u64), String> {
        platform::Platform::host_mem(self)
    }
    fn snapshot(&mut self, deadline: Instant) -> Result<ProcessSnapshot, String> {
        platform::Platform::snapshot(self, deadline)
    }
    fn process(&mut self, pid: u32) -> Result<ProcessInfo, String> {
        platform::Platform::process(self, pid)
    }
    fn memory(&mut self, pid: u32, identity: u64, deadline: Instant) -> MemoryInfo {
        platform::Platform::memory(self, pid, identity, deadline)
    }
    fn threads(
        &mut self,
        pid: u32,
        identity: u64,
        limit: usize,
        deadline: Instant,
    ) -> Result<ThreadSnapshot, String> {
        platform::Platform::threads(self, pid, identity, limit, deadline)
    }
}

#[derive(Clone, Copy, Debug, Hash, Eq, PartialEq)]
enum CpuKey {
    Process {
        pid: u32,
        identity: u64,
    },
    Thread {
        pid: u32,
        process_identity: u64,
        tid: u64,
        identity: u64,
    },
}
type Baselines = HashMap<CpuKey, (Instant, u64)>;

#[derive(Default)]
struct State {
    roots: HashMap<u32, Result<u64, String>>,
    prev: Baselines,
    // Core count, idle ticks, total ticks. Discard the baseline on topology
    // changes, counter regression or a failed host CPU read.
    host_prev: Option<(u32, u64, u64)>,
}

pub struct Collector {
    state: State,
    platform: platform::Platform,
}
impl Collector {
    pub fn new() -> Self {
        Self {
            state: State::default(),
            platform: platform::Platform::new(),
        }
    }
    pub fn configure(&mut self, cfg: &Config) {
        self.state.configure(&mut self.platform, cfg);
    }
    pub fn sample(&mut self, cfg: &Config, thr: bool) -> Value {
        self.state.sample(&mut self.platform, cfg, thr)
    }
}

struct Observed {
    info: ProcessInfo,
    at: Instant,
}
fn observed(backend: &mut impl Backend, pid: u32) -> Result<Observed, String> {
    let info = backend.process(pid)?;
    if info.pid != pid {
        return Err("process:pid_changed".into());
    }
    // A permission-limited enumeration skeleton is not a lifetime identity.
    // Raw Linux start ticks can be zero, so require both unknown markers.
    if info.identity == 0 && info.created_100ns.is_none() {
        return Err("process:identity_unavailable".into());
    }
    Ok(Observed {
        info,
        at: Instant::now(),
    })
}
fn rate(prev: Option<&(Instant, u64)>, at: Instant, total: u64) -> Option<f64> {
    let (old_time, old_total) = prev?;
    let seconds = at.checked_duration_since(*old_time)?.as_secs_f64();
    if seconds <= 0. {
        return None;
    }
    Some(total.checked_sub(*old_total)? as f64 / 10_000_000. / seconds * 100.)
}
fn cpu(
    key: Option<CpuKey>,
    total: Option<u64>,
    at: Instant,
    cores: u32,
    prev: &Baselines,
    next: &mut Baselines,
    issues: &mut Vec<String>,
) -> (Option<f64>, Option<f64>) {
    let Some(total) = total else {
        issues.push("cpu:unavailable".into());
        return (None, None);
    };
    let Some(key) = key else {
        issues.push("cpu:identity_unavailable".into());
        return (None, None);
    };
    let single = rate(prev.get(&key), at, total);
    next.insert(key, (at, total));
    if single.is_none() {
        issues.push("cpu:warmup".into());
    }
    (
        single,
        single.filter(|_| cores != 0).map(|n| n / cores as f64),
    )
}
fn unavailable(pid: u32, groups: &[String], reason: &str) -> Value {
    json!({"pid":pid,"ppid":null,"name":null,"groups":groups,"created_100ns":null,
        "cpu_time_ms":null,"cpu_single_percent":null,"cpu_machine_percent":null,
        "rss_bytes":null,"private_commit_bytes":null,"uss_bytes":null,"threads":[],"issues":[reason]})
}

fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

impl State {
    fn configure(&mut self, backend: &mut impl Backend, cfg: &Config) {
        self.roots.clear();
        for group in &cfg.groups {
            for &pid in &group.pids {
                self.roots
                    .entry(pid)
                    .or_insert_with(|| observed(backend, pid).map(|o| o.info.identity));
            }
        }
        // Retain previous CPU baselines: explicit configure rebinds roots,
        // but only identical lifetimes can reuse a previous measurement.
    }

    fn sample(&mut self, backend: &mut impl Backend, cfg: &Config, thr: bool) -> Value {
        let deadline = Instant::now() + MAX_WORK;
        let timestamp = timestamp();
        let cores = backend.cores();
        let mut host_issues = vec![];
        let host_cpu = match backend.host_cpu() {
            Ok((idle, total)) => {
                let previous = self.host_prev.replace((cores, idle, total));
                let ratio = previous.and_then(|(old_cores, i, t)| {
                    if old_cores != cores {
                        return None;
                    }
                    let dt = total.checked_sub(t)?;
                    let di = idle.checked_sub(i)?;
                    if dt == 0 || di > dt {
                        return None;
                    }
                    Some((dt - di) as f64 / dt as f64 * 100.)
                });
                if ratio.is_none() {
                    host_issues.push("host_cpu:warmup_or_no_delta".into());
                }
                ratio
            }
            Err(e) => {
                self.host_prev = None;
                host_issues.push(e);
                None
            }
        };
        let host_mem = backend.host_mem().map_err(|e| host_issues.push(e)).ok();
        let host = json!({"cpu_percent":host_cpu,
            "memory_total_bytes":host_mem.map(|m|m.0),
            "memory_available_bytes":host_mem.map(|m|m.1),"issues":host_issues});
        let mut problems = vec![];
        let mut process_partial = false;
        let mut thread_partial = false;
        let mut bounded = false;

        let mut seen_processes: HashMap<u32, Result<Observed, String>> = HashMap::new();
        let mut memberships: BTreeMap<u32, Vec<String>> = BTreeMap::new();
        // Prefer known roots over discretionary descendants under the cap.
        // Iterate in deterministic group/PID order, not hash iteration order.
        for group in &cfg.groups {
            for &pid in &group.pids {
                let groups = memberships.entry(pid).or_default();
                if !groups.contains(&group.name) {
                    groups.push(group.name.clone());
                }
                seen_processes.entry(pid).or_insert_with(|| {
                    let Some(pinned) = self.roots.get(&pid) else {
                        return Err("root:not_configured".into());
                    };
                    let identity = match pinned {
                        Ok(identity) => *identity,
                        Err(e) => return Err(format!("root_at_configure:{e}")),
                    };
                    if Instant::now() >= deadline {
                        bounded = true;
                        return Err("process:work_limit".into());
                    }
                    observed(backend, pid).and_then(|o| {
                        if o.info.identity == identity {
                            Ok(o)
                        } else {
                            Err("root_pid_reused".into())
                        }
                    })
                });
            }
        }

        // A direct root is sampled by PID; a global enumeration is required
        // only to discover descendants. Snapshot failure must not discard
        // the known root's independently accessible metrics.
        let mut snapshot = HashMap::new();
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        if cfg.groups.iter().any(|g| g.include_descendants) {
            if Instant::now() >= deadline {
                bounded = true;
            } else {
                match backend.snapshot(deadline) {
                    Ok(snap) => {
                        process_partial |= !snap.issues.is_empty();
                        problems.extend(snap.issues);
                        for p in snap.processes {
                            if p.pid == 0 {
                                continue; // PID zero is not a configured user process.
                            }
                            if snapshot.insert(p.pid, p).is_some() {
                                process_partial = true;
                                problems.push("process_snapshot:duplicate_pid".into());
                            }
                        }
                        for p in snapshot.values() {
                            children.entry(p.ppid).or_default().push(p.pid);
                        }
                        for kids in children.values_mut() {
                            kids.sort_unstable();
                        }
                    }
                    Err(e) => {
                        process_partial = true;
                        problems.push(e);
                    }
                }
            }
        }

        for group in &cfg.groups {
            if !group.include_descendants {
                continue;
            }
            let mut visited = HashSet::new();
            let mut q: VecDeque<u32> = group.pids.iter().copied().collect();
            visited.extend(group.pids.iter().copied());
            while let Some(parent) = q.pop_front() {
                if Instant::now() >= deadline {
                    bounded = true;
                    break;
                }
                let Some(Ok(parent_sample)) = seen_processes.get(&parent) else {
                    continue;
                };
                let parent_identity = parent_sample.info.identity;
                // If a root was absent from the snapshot (or its PID referred
                // to another lifetime), its descendant coverage is uncertain.
                if !snapshot
                    .get(&parent)
                    .is_some_and(|p| p.identity == parent_identity)
                {
                    process_partial = true;
                    problems.push(format!(
                        "descendant_parent_{parent}:snapshot_missing_or_changed"
                    ));
                    continue;
                }
                for &kid in children.get(&parent).into_iter().flatten() {
                    if !visited.insert(kid) {
                        continue;
                    }
                    if Instant::now() >= deadline
                        || (!seen_processes.contains_key(&kid) && seen_processes.len() >= PROC_CAP)
                    {
                        bounded = true;
                        break;
                    }
                    let snap_child = &snapshot[&kid];
                    let result = seen_processes
                        .entry(kid)
                        .or_insert_with(|| observed(backend, kid));
                    match result {
                        Ok(child)
                            if child.info.identity == snap_child.identity
                                && child.info.ppid == parent
                                && child.info.identity >= parent_identity =>
                        {
                            let gs = memberships.entry(kid).or_default();
                            if !gs.contains(&group.name) {
                                gs.push(group.name.clone());
                            }
                            q.push_back(kid);
                        }
                        Ok(_) => {
                            process_partial = true;
                            problems.push(format!(
                                "descendant_{kid}:snapshot_generation_or_parent_changed"
                            ));
                        }
                        Err(e) => {
                            process_partial = true;
                            problems.push(format!("descendant_{kid}:{e}"));
                        }
                    }
                }
            }
        }

        if bounded {
            process_partial = true;
            problems.push("process_scope_work_limit".into());
        }
        let mut next = Baselines::new();
        let mut rows = Vec::with_capacity(memberships.len());
        let mut thread_count = 0usize;
        for (pid, groups) in memberships {
            let o = match seen_processes.get(&pid) {
                Some(Ok(o)) => o,
                Some(Err(e)) => {
                    process_partial = true;
                    rows.push(unavailable(pid, &groups, e));
                    continue;
                }
                None => {
                    process_partial = true;
                    rows.push(unavailable(pid, &groups, "process:snapshot_missing"));
                    continue;
                }
            };
            let (p, at) = (&o.info, o.at);
            let mut issues = vec![];
            if p.created_100ns.is_none() {
                issues.push("created:unavailable".into());
            }
            let (single, machine) = cpu(
                Some(CpuKey::Process {
                    pid,
                    identity: p.identity,
                }),
                p.cpu_time_100ns,
                at,
                cores,
                &self.prev,
                &mut next,
                &mut issues,
            );
            let memory = if Instant::now() >= deadline {
                MemoryInfo {
                    issues: vec!["memory:work_limit".into()],
                    ..Default::default()
                }
            } else {
                backend.memory(pid, p.identity, deadline)
            };
            issues.extend(memory.issues);
            // null is a real unknown/unsupported measurement, never an
            // inferred zero or substitution of a different memory metric.
            if memory.rss_bytes.is_none() {
                issues.push("memory:rss_unavailable".into());
            }
            if memory.private_commit_bytes.is_none() {
                issues.push("memory:private_commit_unavailable".into());
            }
            if memory.uss_bytes.is_none() {
                issues.push("memory:uss_unavailable".into());
            }

            let mut thread_rows = vec![];
            if thr {
                let remain = THREAD_CAP - thread_count;
                if remain == 0 || Instant::now() >= deadline {
                    thread_partial = true;
                    issues.push("threads:work_limit".into());
                } else {
                    match backend.threads(pid, p.identity, remain, deadline) {
                        Err(e) => {
                            thread_partial = true;
                            issues.push(e);
                        }
                        Ok(mut sample) => {
                            thread_partial |= !sample.issues.is_empty();
                            issues.extend(sample.issues);
                            if sample.threads.is_empty() {
                                thread_partial = true;
                                issues.push("threads:snapshot_missing".into());
                            }
                            if sample.threads.len() > remain {
                                thread_partial = true;
                                issues.push("threads:work_limit".into());
                                sample.threads.truncate(remain);
                            }
                            // Limit applies to records examined/returned, not
                            // merely to valid rows (invalid IDs cannot bypass it).
                            thread_count += sample.threads.len();
                            let mut tids = HashSet::new();
                            for mut t in sample.threads {
                                if t.tid == 0 || t.tid > MAX_SAFE_JSON_INT || !tids.insert(t.tid) {
                                    thread_partial = true;
                                    issues.push("threads:invalid_or_duplicate_tid".into());
                                    continue;
                                }
                                if t.identity.is_none() {
                                    thread_partial = true;
                                }
                                if t.created_100ns.is_none()
                                    && !t.issues.iter().any(|x| {
                                        x.starts_with("created:")
                                            || x.starts_with("thread_creation")
                                    })
                                {
                                    t.issues.push("created:unavailable".into());
                                }
                                let key = t.identity.map(|identity| CpuKey::Thread {
                                    pid,
                                    process_identity: p.identity,
                                    tid: t.tid,
                                    identity,
                                });
                                let (single, machine) = cpu(
                                    key,
                                    t.cpu_time_100ns,
                                    t.sampled_at,
                                    cores,
                                    &self.prev,
                                    &mut next,
                                    &mut t.issues,
                                );
                                thread_rows.push(json!({"tid":t.tid,"name":t.name,
                                    "created_100ns":t.created_100ns.map(|n|n.to_string()),
                                    "cpu_time_ms":t.cpu_time_100ns.map(|n|n/10_000),
                                    "cpu_single_percent":single,"cpu_machine_percent":machine,
                                    "issues":t.issues}));
                            }
                            thread_rows.sort_by_key(|v| v["tid"].as_u64());
                        }
                    }
                }
            }
            rows.push(
                json!({"pid":pid,"ppid":p.ppid,"name":p.name,"groups":groups,
                "created_100ns":p.created_100ns.map(|n|n.to_string()),
                "cpu_time_ms":p.cpu_time_100ns.map(|n|n/10_000),
                "cpu_single_percent":single,"cpu_machine_percent":machine,
                "rss_bytes":memory.rss_bytes,"private_commit_bytes":memory.private_commit_bytes,
                "uss_bytes":memory.uss_bytes,"threads":thread_rows,"issues":issues}),
            );
        }
        if process_partial {
            problems.push("process_scope_partial".into());
        }
        if thr && (process_partial || thread_partial) {
            problems.push("thread_scope_partial".into());
        }
        self.prev = next;
        json!({"timestamp_ms":timestamp,"logical_cores":cores,"host":host,
            "processes":rows,"issues":problems})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Group;

    #[derive(Default)]
    struct Mock {
        procs: HashMap<u32, ProcessInfo>,
        snap: Option<Vec<ProcessInfo>>,
        fail_snapshot: bool,
        snapshots: usize,
        host: (u64, u64),
        threads: HashMap<u32, Vec<ThreadInfo>>,
    }
    fn process(pid: u32, ppid: u32, identity: u64) -> ProcessInfo {
        ProcessInfo {
            pid,
            ppid,
            name: format!("p{pid}"),
            identity,
            created_100ns: Some(identity),
            cpu_time_100ns: Some(10_000),
        }
    }
    fn thread(tid: u64, id: Option<u64>) -> ThreadInfo {
        ThreadInfo {
            tid,
            name: None,
            identity: id,
            created_100ns: None,
            cpu_time_100ns: Some(1000),
            sampled_at: Instant::now(),
            issues: vec![],
        }
    }
    impl Backend for Mock {
        fn cores(&self) -> u32 {
            4
        }
        fn host_cpu(&mut self) -> Result<(u64, u64), String> {
            Ok(self.host)
        }
        fn host_mem(&mut self) -> Result<(u64, u64), String> {
            Ok((1024, 512))
        }
        fn snapshot(&mut self, _: Instant) -> Result<ProcessSnapshot, String> {
            self.snapshots += 1;
            if self.fail_snapshot {
                return Err("snapshot:mock_error".into());
            }
            Ok(ProcessSnapshot {
                processes: self
                    .snap
                    .clone()
                    .unwrap_or_else(|| self.procs.values().cloned().collect()),
                issues: vec![],
            })
        }
        fn process(&mut self, pid: u32) -> Result<ProcessInfo, String> {
            self.procs
                .get(&pid)
                .cloned()
                .ok_or_else(|| "process:missing".into())
        }
        fn memory(&mut self, _: u32, _: u64, _: Instant) -> MemoryInfo {
            MemoryInfo {
                rss_bytes: Some(100),
                private_commit_bytes: None,
                uss_bytes: Some(75),
                issues: vec![],
            }
        }
        fn threads(
            &mut self,
            pid: u32,
            _: u64,
            _: usize,
            _: Instant,
        ) -> Result<ThreadSnapshot, String> {
            let mut threads = self.threads.get(&pid).cloned().unwrap_or_default();
            for t in &mut threads {
                t.sampled_at = Instant::now();
            }
            Ok(ThreadSnapshot {
                threads,
                issues: vec![],
            })
        }
    }
    fn cfg(groups: &[(&str, &[u32], bool)]) -> Config {
        Config {
            groups: groups
                .iter()
                .map(|(name, pids, include)| Group {
                    name: (*name).into(),
                    pids: pids.to_vec(),
                    include_descendants: *include,
                })
                .collect(),
            directories: vec![],
        }
    }
    fn has(v: &Value, key: &str) -> bool {
        v["issues"].as_array().unwrap().contains(&json!(key))
    }

    #[test]
    fn direct_scopes_deduplicate_and_keep_baselines_on_reconfigure() {
        let mut b = Mock::default();
        b.procs.insert(1, process(1, 0, 100));
        b.host = (50, 100);
        b.fail_snapshot = true; // irrelevant for direct PID scopes
        let c = cfg(&[("a", &[1], false), ("b", &[1], false)]);
        let mut s = State::default();
        s.configure(&mut b, &c);
        let first = s.sample(&mut b, &c, false);
        assert_eq!(b.snapshots, 0);
        assert_eq!(first["processes"].as_array().unwrap().len(), 1);
        assert_eq!(first["processes"][0]["groups"], json!(["a", "b"]));
        assert!(first["processes"][0]["cpu_single_percent"].is_null());
        assert!(!has(&first, "process_scope_partial"));
        let c = cfg(&[("renamed", &[1], false)]);
        s.configure(&mut b, &c);
        b.host = (60, 200);
        b.procs.get_mut(&1).unwrap().cpu_time_100ns = Some(20_000);
        let second = s.sample(&mut b, &c, false);
        assert_eq!(second["host"]["cpu_percent"], 90.);
        assert!(second["processes"][0]["cpu_single_percent"].is_number());
        assert_eq!(second["processes"][0]["groups"], json!(["renamed"]));
    }
    #[test]
    fn root_pid_reuse_requires_explicit_rebind_and_warmup() {
        let mut b = Mock::default();
        b.procs.insert(8, process(8, 1, 100));
        let c = cfg(&[("a", &[8], false)]);
        let mut s = State::default();
        s.configure(&mut b, &c);
        s.sample(&mut b, &c, false);
        b.procs.insert(8, process(8, 1, 200));
        let reused = s.sample(&mut b, &c, true);
        assert!(has(&reused, "process_scope_partial"));
        assert!(has(&reused, "thread_scope_partial"));
        assert_eq!(reused["processes"][0]["issues"], json!(["root_pid_reused"]));
        s.configure(&mut b, &c);
        let rebound = s.sample(&mut b, &c, false);
        assert_eq!(rebound["processes"][0]["created_100ns"], "200");
        assert!(rebound["processes"][0]["cpu_single_percent"].is_null());
        assert!(!has(&rebound, "process_scope_partial"));
    }
    #[test]
    fn snapshot_failure_and_stale_child_keep_direct_metrics() {
        let mut b = Mock::default();
        b.procs.insert(1, process(1, 0, 100));
        b.procs.insert(2, process(2, 1, 200));
        b.procs.insert(3, process(3, 1, 300));
        let c = cfg(&[("a", &[1], true), ("b", &[2], false)]);
        let mut s = State::default();
        s.configure(&mut b, &c);
        b.snap = Some(b.procs.values().cloned().collect());
        b.procs.insert(3, process(3, 1, 400)); // stale snapshot identity
        let a = s.sample(&mut b, &c, false);
        assert!(has(&a, "process_scope_partial"));
        assert_eq!(a["processes"].as_array().unwrap().len(), 2);
        assert_eq!(a["processes"][0]["rss_bytes"], 100);
        // Memberships contain both the directly configured and discovered groups.
        assert_eq!(a["processes"][1]["groups"], json!(["b", "a"]));
        b.fail_snapshot = true;
        let missing = s.sample(&mut b, &c, false);
        assert!(has(&missing, "process_scope_partial"));
        assert_eq!(missing["processes"].as_array().unwrap().len(), 2);
        assert_eq!(missing["processes"][0]["rss_bytes"], 100);
    }
    #[test]
    fn process_and_thread_caps_are_marked_and_never_fake_totals() {
        let mut b = Mock::default();
        b.procs.insert(1, process(1, 0, 100));
        for pid in 2..=270 {
            b.procs.insert(pid, process(pid, 1, 100 + pid as u64));
        }
        b.threads.insert(
            1,
            (1..=THREAD_CAP as u64 + 1)
                .map(|tid| thread(tid, Some(tid)))
                .collect(),
        );
        let c = cfg(&[("a", &[1], true)]);
        let mut s = State::default();
        s.configure(&mut b, &c);
        let a = s.sample(&mut b, &c, true);
        assert_eq!(a["processes"].as_array().unwrap().len(), PROC_CAP);
        assert_eq!(
            a["processes"][0]["threads"].as_array().unwrap().len(),
            THREAD_CAP
        );
        assert!(has(&a, "process_scope_partial"));
        assert!(has(&a, "thread_scope_partial"));
        let b = s.sample(&mut b, &c, false);
        assert!(has(&b, "process_scope_partial"));
        assert!(!has(&b, "thread_scope_partial"));
    }
    #[test]
    fn native_identity_preserves_thread_rates_without_false_creation_time() {
        let mut b = Mock::default();
        b.procs.insert(1, process(1, 0, 100));
        b.threads
            .insert(1, vec![thread(7, Some(45)), thread(8, None)]);
        let c = cfg(&[("a", &[1], false)]);
        let mut s = State::default();
        s.configure(&mut b, &c);
        let a = s.sample(&mut b, &c, true);
        let sample = s.sample(&mut b, &c, true);
        assert!(a["processes"][0]["threads"][0]["cpu_single_percent"].is_null());
        let t = &sample["processes"][0]["threads"];
        assert!(t[0]["created_100ns"].is_null());
        assert_eq!(t[0]["cpu_single_percent"], 0.);
        assert!(t[1]["cpu_single_percent"].is_null());
        assert!(has(&sample, "thread_scope_partial"));
        assert!(!has(&sample, "process_scope_partial"));
        b.threads.insert(1, vec![thread(7, Some(46))]);
        assert!(
            s.sample(&mut b, &c, true)["processes"][0]["threads"][0]["cpu_single_percent"]
                .is_null()
        );
    }
}
