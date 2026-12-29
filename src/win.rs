use super::Config;
#[path = "native.rs"]
mod native;
use native::{Handle, Proc};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
type Identity = (u32, Option<u32>, u64);
type Baselines = HashMap<Identity, (Instant, u64)>;
fn snapshot_generation(parent: u64, child: u64, cutoff: u64) -> bool {
    parent <= child && child <= cutoff
}
const PROC_CAP: usize = 256;
const THREAD_CAP: usize = 4096;
const MAX_WORK: Duration = Duration::from_secs(3);
type OpenProc = Result<(Handle, u64, u64, Instant), String>;
fn opened(pid: u32) -> OpenProc {
    let h = native::open(pid, false)?;
    let (c, t) = native::times(&h, false)?;
    Ok((h, c, t, Instant::now()))
}
fn unavailable(pid: u32, groups: &[String], reason: &str) -> Value {
    json!({"pid":pid,"ppid":null,"name":null,"groups":groups,"created_100ns":null,"cpu_time_ms":null,"cpu_single_percent":null,"cpu_machine_percent":null,"rss_bytes":null,"private_commit_bytes":null,"uss_bytes":null,"threads":[],"issues":[reason]})
}
fn rate(prev: Option<&(Instant, u64)>, at: Instant, total: u64) -> Option<f64> {
    let (t, c) = prev?;
    let d = at.checked_duration_since(*t)?.as_secs_f64();
    if d <= 0.0 {
        return None;
    }
    Some((total.checked_sub(*c)? as f64 / 10_000_000.) / d * 100.)
}
fn rates(
    key: Identity,
    t: u64,
    at: Instant,
    cores: u32,
    prev: &Baselines,
    next: &mut Baselines,
) -> (Option<f64>, Option<f64>) {
    let p = rate(prev.get(&key), at, t);
    next.insert(key, (at, t));
    (p, p.filter(|_| cores != 0).map(|x| x / cores as f64))
}
pub struct Collector {
    roots: HashMap<u32, Result<u64, String>>,
    prev: Baselines,
    host_prev: Option<(u64, u64)>,
}
impl Collector {
    pub fn new() -> Self {
        Self {
            roots: HashMap::new(),
            prev: HashMap::new(),
            host_prev: None,
        }
    }
    pub fn configure(&mut self, cfg: &Config) {
        // An explicit configure rebinds every root PID to its current
        // creation time (or records its failure), including existing PIDs.
        // CPU baselines belong to identities, not group names: the next
        // sample can safely reuse matching identities from the prior sample.
        // Newly bound/recycled identities will warm up; host CPU is independent.
        self.roots.clear();
        for g in &cfg.groups {
            for &pid in &g.pids {
                self.roots
                    .entry(pid)
                    .or_insert_with(|| opened(pid).map(|(_, c, _, _)| c));
            }
        }
    }
    pub fn sample(&mut self, cfg: &Config, thr: bool) -> Value {
        let start = Instant::now();
        let cores = native::cores();
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let mut problems = vec![];
        let mut process_scope_partial = false;
        let mut thread_scope_partial = false;
        let mut hissues = vec![];
        let mut next = Baselines::new();
        let host_cpu = if cores > 64 {
            self.host_prev = None;
            hissues.push("host_cpu:processor_groups_unsupported".into());
            None
        } else {
            match native::host_cpu() {
                Ok(v) => {
                    let prev = self.host_prev.replace(v);
                    let p = prev.and_then(|(i, t)| {
                        let dt = v.1.checked_sub(t)?;
                        let di = v.0.checked_sub(i)?;
                        if dt == 0 || di > dt {
                            return None;
                        }
                        Some((dt - di) as f64 / dt as f64 * 100.)
                    });
                    if p.is_none() {
                        hissues.push("host_cpu:warmup_or_no_delta".to_owned())
                    }
                    p
                }
                Err(e) => {
                    self.host_prev = None;
                    hissues.push(e);
                    None
                }
            }
        };
        let mem = native::host_mem().map_err(|e| hissues.push(e)).ok();
        let host = json!({"cpu_percent":host_cpu,"memory_total_bytes":mem.map(|x|x.0),"memory_available_bytes":mem.map(|x|x.1),"issues":hissues});
        let mut rows = vec![];
        if !self.roots.is_empty() {
            match native::snapshot(thr) {
                Err(e) => {
                    process_scope_partial = true;
                    problems.push(e.clone());
                    let mut all: BTreeMap<u32, Vec<String>> = BTreeMap::new();
                    for g in &cfg.groups {
                        for &p in &g.pids {
                            all.entry(p).or_default().push(g.name.clone())
                        }
                    }
                    for (p, g) in all {
                        rows.push(unavailable(p, &g, &e))
                    }
                }
                Ok(snap) => {
                    process_scope_partial |= snap
                        .issues
                        .iter()
                        .any(|i| i.starts_with("process_snapshot"));
                    thread_scope_partial |=
                        snap.issues.iter().any(|i| i.starts_with("thread_snapshot"));
                    problems.extend(snap.issues);
                    let procs: HashMap<u32, Proc> =
                        snap.procs.into_iter().map(|p| (p.pid, p)).collect();
                    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
                    for p in procs.values() {
                        children.entry(p.ppid).or_default().push(p.pid)
                    }
                    for v in children.values_mut() {
                        v.sort_unstable()
                    }
                    let mut tids: HashMap<u32, Vec<u32>> = HashMap::new();
                    for (pid, tid) in snap.tids {
                        tids.entry(pid).or_default().push(tid)
                    }
                    let mut observed: HashMap<u32, OpenProc> = HashMap::new();
                    let mut groups: BTreeMap<u32, Vec<String>> = BTreeMap::new();
                    for (&p, pinned) in &self.roots {
                        observed.insert(
                            p,
                            match pinned {
                                Err(e) => Err(format!("root_at_configure:{e}")),
                                Ok(created) => opened(p).and_then(|o| {
                                    if o.1 == *created {
                                        Ok(o)
                                    } else {
                                        Err("root_pid_reused".into())
                                    }
                                }),
                            },
                        );
                    }
                    let mut bounded = false;
                    for g in &cfg.groups {
                        let mut seen: HashSet<u32> = HashSet::new();
                        let mut q = VecDeque::new();
                        for &p in &g.pids {
                            groups.entry(p).or_default().push(g.name.clone());
                            if seen.insert(p) {
                                q.push_back(p)
                            }
                        }
                        if !g.include_descendants {
                            continue;
                        }
                        while let Some(p) = q.pop_front() {
                            let Some(Ok((_, pc, _, _))) = observed.get(&p) else {
                                continue;
                            };
                            let pc = *pc;
                            for &kid in children.get(&p).into_iter().flatten() {
                                if !seen.insert(kid) {
                                    continue;
                                }
                                if (!observed.contains_key(&kid) && observed.len() >= PROC_CAP)
                                    || start.elapsed() > MAX_WORK
                                {
                                    bounded = true;
                                    break;
                                }
                                let res = observed.entry(kid).or_insert_with(|| opened(kid));
                                match res {
                                    Ok((_, kc, _, _))
                                        if snapshot_generation(pc, *kc, snap.cutoff_100ns) =>
                                    {
                                        let gs = groups.entry(kid).or_default();
                                        if !gs.contains(&g.name) {
                                            gs.push(g.name.clone())
                                        }
                                        q.push_back(kid)
                                    }
                                    Ok(_) => {
                                        process_scope_partial = true;
                                        problems.push(format!(
                                            "descendant_{kid}:snapshot_generation_changed"
                                        ));
                                    }
                                    Err(e) => {
                                        process_scope_partial = true;
                                        problems.push(format!("descendant_{kid}:{e}"));
                                    }
                                }
                            }
                        }
                    }
                    if bounded {
                        process_scope_partial = true;
                        problems.push("process_scope_work_limit".into())
                    }
                    let page = native::page_size();
                    let mut thread_count = 0;
                    for (pid, gs) in groups {
                        let Some(open) = observed.get(&pid) else {
                            process_scope_partial = true;
                            continue;
                        };
                        let (h, created, t, at) = match open {
                            Err(e) => {
                                process_scope_partial = true;
                                rows.push(unavailable(pid, &gs, e));
                                continue;
                            }
                            Ok(o) => o,
                        };
                        let mut pi = vec![];
                        let (one, machine) =
                            rates((pid, None, *created), *t, *at, cores, &self.prev, &mut next);
                        if one.is_none() {
                            pi.push("cpu:warmup".into())
                        }
                        let info = procs.get(&pid);
                        if info.is_none() {
                            process_scope_partial = true;
                            pi.push("process_snapshot_missing".into())
                        }
                        let mut rss = None;
                        let mut privb = None;
                        let mut uss = None;
                        // Hold the original live process handle. A new memory handle is independently checked.
                        let memory = if start.elapsed() <= MAX_WORK {
                            native::open(pid, true).and_then(|mh| {
                                let (c, _) = native::times(&mh, false)?;
                                if c != *created {
                                    return Err("memory:pid_reused".into());
                                }
                                let (r, p) = native::rss(&mh)?;
                                rss = Some(r);
                                privb = Some(p);
                                uss = Some(native::uss(&mh, r, page)?);
                                Ok(())
                            })
                        } else {
                            Err("memory:work_limit".into())
                        };
                        if let Err(e) = memory {
                            pi.push(e);
                            if rss.is_none() {
                                if let Ok((r, p)) = native::rss(h) {
                                    rss = Some(r);
                                    privb = Some(p)
                                }
                            }
                        }
                        let mut ts = vec![];
                        if thr {
                            let ids = tids.remove(&pid).unwrap_or_default();
                            if ids.is_empty() {
                                thread_scope_partial = true;
                                pi.push("threads:snapshot_missing".into());
                            }
                            for tid in ids {
                                if thread_count >= THREAD_CAP || start.elapsed() > MAX_WORK {
                                    thread_scope_partial = true;
                                    pi.push("threads:work_limit".into());
                                    break;
                                }
                                thread_count += 1;
                                let result = native::thread(pid, tid).and_then(|th| {
                                    let (c, t) = native::times(&th, true)?;
                                    if !snapshot_generation(*created, c, snap.cutoff_100ns) {
                                        return Err("thread:snapshot_generation_changed".into());
                                    }
                                    let (one, machine) = rates(
                                        (pid, Some(tid), c),
                                        t,
                                        Instant::now(),
                                        cores,
                                        &self.prev,
                                        &mut next,
                                    );
                                    let n = native::thread_name(&th);
                                    Ok(json!({"tid":tid,"name":n,"created_100ns":c.to_string(),"cpu_time_ms":t/10000,"cpu_single_percent":one,"cpu_machine_percent":machine,"issues":if one.is_some(){vec![]}else{vec!["cpu:warmup"]}}))
                                });
                                if result.is_err() {
                                    thread_scope_partial = true;
                                }
                                ts.push(result.unwrap_or_else(|e|json!({"tid":tid,"name":null,"created_100ns":null,"cpu_time_ms":null,"cpu_single_percent":null,"cpu_machine_percent":null,"issues":[e]})));
                            }
                            ts.sort_by_key(|v| v["tid"].as_u64());
                        }
                        rows.push(json!({"pid":pid,"ppid":info.map(|p|p.ppid),"name":info.map(|p|&p.name),"groups":gs,"created_100ns":created.to_string(),"cpu_time_ms":t/10000,"cpu_single_percent":one,"cpu_machine_percent":machine,"rss_bytes":rss,"private_commit_bytes":privb,"uss_bytes":uss,"threads":ts,"issues":pi}));
                    }
                }
            }
        }
        // Keep both stable top-level completeness markers and granular
        // issues. A consumer must not present sums over omitted processes
        // or threads as complete totals. Threads not requested are not errors.
        if process_scope_partial {
            problems.push("process_scope_partial".into());
        }
        if thr && (process_scope_partial || thread_scope_partial) {
            problems.push("thread_scope_partial".into());
        }
        self.prev = next;
        json!({"timestamp_ms":timestamp,"logical_cores":cores,"host":host,"processes":rows,"issues":problems})
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_stale_toolhelp_parent_edges_and_post_snapshot_births() {
        assert!(snapshot_generation(100, 150, 200));
        assert!(!snapshot_generation(151, 150, 200));
        assert!(!snapshot_generation(100, 201, 200));
    }
    #[test]
    fn delta_has_no_fake_first_zero() {
        let t = Instant::now();
        assert_eq!(rate(None, t, 0), None);
        let old = (t, 20);
        assert_eq!(
            rate(Some(&old), t + Duration::from_secs(1), 10_000_020),
            Some(100.)
        );
        assert_eq!(rate(Some(&old), t + Duration::from_secs(1), 19), None)
    }
    #[test]
    fn identity_separates_recycled_tid() {
        let t = Instant::now();
        let mut a = Baselines::new();
        a.insert((1, Some(3), 99), (t, 0));
        let mut b = Baselines::new();
        assert_eq!(
            rates(
                (1, Some(3), 100),
                50,
                t + Duration::from_secs(1),
                4,
                &a,
                &mut b
            ),
            (None, None)
        );
        assert_eq!(
            rates(
                (1, Some(3), 99),
                10_000_000,
                t + Duration::from_secs(1),
                4,
                &a,
                &mut b
            ),
            (Some(100.), Some(25.))
        )
    }
}

#[cfg(test)]
mod live_scope_tests {
    use super::*;
    use crate::Group;
    #[test]
    fn overlapping_groups_return_one_self_row_and_real_tids() {
        let pid = std::process::id();
        let cfg = Config {
            groups: ["first", "second"]
                .iter()
                .map(|name| Group {
                    name: (*name).into(),
                    pids: vec![pid],
                    include_descendants: false,
                })
                .collect(),
            directories: vec![],
        };
        let mut c = Collector::new();
        c.configure(&cfg);
        let a = c.sample(&cfg, true);
        let rows = a["processes"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        let me = &rows[0];
        assert_eq!(me["pid"], pid);
        assert_eq!(me["groups"], json!(["first", "second"]));
        assert!(me["cpu_single_percent"].is_null());
        assert!(me["rss_bytes"].as_u64().unwrap() > 0);
        assert!(me["threads"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["tid"].as_u64().is_some_and(|id| id != 0)));
        std::thread::sleep(Duration::from_millis(50));
        let b = c.sample(&cfg, false);
        assert!(b["processes"][0]["cpu_single_percent"].is_number());
        assert_eq!(b["processes"][0]["threads"], json!([]));
    }
    #[test]
    fn not_present_root_returns_reason_not_zero() {
        let cfg = Config {
            groups: vec![Group {
                name: "not-running".into(),
                pids: vec![0xffff_fffe],
                include_descendants: true,
            }],
            directories: vec![],
        };
        let mut c = Collector::new();
        c.configure(&cfg);
        let a = c.sample(&cfg, true);
        let p = &a["processes"][0];
        assert_eq!(p["pid"], 0xffff_fffeu32);
        assert!(p["rss_bytes"].is_null());
        assert!(p["cpu_machine_percent"].is_null());
        assert!(!p["issues"].as_array().unwrap().is_empty());
        let issues = a["issues"].as_array().unwrap();
        assert!(issues.contains(&json!("process_scope_partial")));
        assert!(issues.contains(&json!("thread_scope_partial")));
        let b = c.sample(&cfg, false);
        assert!(b["issues"]
            .as_array()
            .unwrap()
            .contains(&json!("process_scope_partial")));
        assert!(!b["issues"]
            .as_array()
            .unwrap()
            .contains(&json!("thread_scope_partial")));
    }
    #[test]
    fn reconfigure_preserves_live_identity_and_host_baseline() {
        let pid = std::process::id();
        let mut cfg = Config {
            groups: vec![Group {
                name: "before".into(),
                pids: vec![pid],
                include_descendants: false,
            }],
            directories: vec![],
        };
        let mut c = Collector::new();
        c.configure(&cfg);
        let a = c.sample(&cfg, true);
        assert!(a["processes"][0]["cpu_single_percent"].is_null());
        let created = a["processes"][0]["created_100ns"].clone();
        let prev_host = c.host_prev;
        let prev = c.prev.clone();
        assert!(!prev.is_empty());
        cfg.groups[0].name = "after".into();
        c.configure(&cfg);
        assert_eq!(c.host_prev, prev_host);
        assert_eq!(c.prev, prev);
        std::thread::sleep(Duration::from_millis(50));
        let b = c.sample(&cfg, true);
        let row = &b["processes"][0];
        assert_eq!(row["groups"], json!(["after"]));
        assert_eq!(row["created_100ns"], created);
        assert!(row["cpu_single_percent"].is_number());
        assert!(row["threads"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["cpu_single_percent"].is_number()));
        if native::cores() <= 64 && prev_host.is_some() {
            assert!(b["host"]["cpu_percent"].is_number());
        }
    }
    #[test]
    fn explicit_reconfigure_rebinds_root_without_reusing_stale_identity() {
        let pid = std::process::id();
        let cfg = Config {
            groups: vec![Group {
                name: "self".into(),
                pids: vec![pid],
                include_descendants: false,
            }],
            directories: vec![],
        };
        let mut c = Collector::new();
        c.configure(&cfg);
        let actual = *c.roots.get(&pid).unwrap().as_ref().unwrap();
        let stale = actual - 1;
        // Simulate a previously pinned, recycled PID; no need to race
        // Windows PID reuse in the test itself.
        c.roots.insert(pid, Ok(stale));
        let now = Instant::now();
        c.prev.insert((pid, None, stale), (now, 0));
        let old = c.sample(&cfg, false);
        assert_eq!(old["processes"][0]["issues"], json!(["root_pid_reused"]));
        c.prev.insert((pid, None, stale), (now, 0));
        c.configure(&cfg);
        assert_eq!(*c.roots.get(&pid).unwrap().as_ref().unwrap(), actual);
        let new = c.sample(&cfg, false);
        assert_eq!(new["processes"][0]["created_100ns"], actual.to_string());
        assert!(new["processes"][0]["cpu_single_percent"].is_null());
    }
}
