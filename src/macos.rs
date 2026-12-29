//! Read-only macOS 64-bit adapter. No helper processes, task_for_pid,
//! private libproc flavors, or access to another process's address space.
//! ABI: Apple XNU bsd/sys/proc_info.h, osfmk/mach/{host_info,thread_info,vm_statistics}.h.
//! Counter units: osfmk/kern/bsd_kern.c (fill_taskprocinfo vs fill_taskthreadinfo).
use super::{MemoryInfo, ProcessInfo, ProcessSnapshot, ThreadInfo, ThreadSnapshot};
use std::{
    ffi::{c_char, c_void},
    io,
    mem::{size_of, size_of_val},
    ptr,
    time::Instant,
};

const PID_TASK_ALL: i32 = 2;
const PID_BSD: i32 = 3;
const PID_SHORT_BSD: i32 = 13;
const PID_THREAD_ID: i32 = 15;
const HOST_CPU: i32 = 3;
const HOST_VM64: i32 = 4;
const THREAD_IDENTIFIER: u32 = 4;
const MAX_PIDS: usize = 100_000;
const FILETIME_EPOCH: u64 = 116_444_736_000_000_000;

#[repr(C)]
#[derive(Default)]
struct Bsd {
    flags: [u32; 3],
    pid: u32,
    ppid: u32,
    ids_and_padding: [u32; 7],
    comm: [u8; 16],
    name: [u8; 32],
    files_to_nice: [u32; 6],
    start_sec: u64,
    start_usec: u64,
}
#[repr(C)]
#[derive(Default)]
struct ShortBsd {
    pid: u32,
    ppid: u32,
    group_and_status: [u32; 2],
    comm: [u8; 16],
    flags_to_rfu: [u32; 8],
}
#[repr(C)]
#[derive(Default)]
struct Task {
    virtual_size: u64,
    resident: u64,
    total_user: u64,
    total_system: u64,
    live_thread_time: [u64; 2],
    policy_to_priority: [i32; 12],
}
#[repr(C)]
#[derive(Default)]
struct All {
    bsd: Bsd,
    task: Task,
}
#[repr(C)]
struct Thread {
    user_ns: u64,
    system_ns: u64,
    scheduler: [i32; 8],
    name: [u8; 64],
}
impl Default for Thread {
    fn default() -> Self {
        Self {
            user_ns: 0,
            system_ns: 0,
            scheduler: [0; 8],
            name: [0; 64],
        }
    }
}
#[repr(C)]
#[derive(Default)]
struct Timebase {
    numer: u32,
    denom: u32,
}
#[repr(C, align(8))]
struct VmWords([u32; 64]);
const _: () = {
    assert!(size_of::<Bsd>() == 136);
    assert!(size_of::<ShortBsd>() == 64);
    assert!(size_of::<Task>() == 96);
    assert!(size_of::<All>() == 232);
    assert!(size_of::<Thread>() == 112);
    assert!(std::mem::offset_of!(Bsd, start_sec) == 120);
};

#[link(name = "proc")]
extern "C" {
    fn proc_listallpids(buf: *mut c_void, bytes: i32) -> i32;
    fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buf: *mut c_void, bytes: i32) -> i32;
}
#[link(name = "System")]
extern "C" {
    static mach_task_self_: u32;
    fn mach_timebase_info(info: *mut Timebase) -> i32;
    fn mach_host_self() -> u32;
    fn mach_port_deallocate(task: u32, port: u32) -> i32;
    fn mach_vm_deallocate(task: u32, address: u64, size: u64) -> i32;
    fn host_statistics(host: u32, flavor: i32, words: *mut i32, count: *mut u32) -> i32;
    fn host_statistics64(host: u32, flavor: i32, words: *mut i32, count: *mut u32) -> i32;
    fn host_page_size(host: u32, size: *mut usize) -> i32;
    fn task_threads(task: u32, out: *mut *mut u32, count: *mut u32) -> i32;
    fn thread_info(th: u32, flavor: u32, words: *mut i32, count: *mut u32) -> i32;
    fn sysctlbyname(
        name: *const c_char,
        out: *mut c_void,
        len: *mut usize,
        new: *mut c_void,
        new_len: usize,
    ) -> i32;
}

fn me() -> u32 {
    unsafe { mach_task_self_ }
}
fn ctext(bytes: &[u8]) -> String {
    String::from_utf8_lossy(&bytes[..bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len())])
        .into_owned()
}
fn birth(sec: u64, usec: u64) -> Option<u64> {
    if usec >= 1_000_000 || sec == 0 {
        return None;
    }
    FILETIME_EPOCH
        .checked_add(sec.checked_mul(10_000_000)?)?
        .checked_add(usec * 10)
}
fn err(domain: &str, error: &io::Error) -> String {
    format!("{domain}:errno_{}", error.raw_os_error().unwrap_or(-1))
}
fn mach_ok(rc: i32, domain: &str) -> Result<(), String> {
    if rc == 0 {
        Ok(())
    } else {
        Err(format!("{domain}:mach_{rc}"))
    }
}
// Private helper is called only with integer/byte-array repr(C) output structs.
// Exact-size enforcement prevents partially initialized/short records.
fn info<T: Default>(pid: u32, flavor: i32, arg: u64) -> io::Result<T> {
    let pid = i32::try_from(pid)
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| io::Error::from_raw_os_error(22))?;
    let mut out = T::default();
    let n = unsafe {
        proc_pidinfo(
            pid,
            flavor,
            arg,
            (&mut out as *mut T).cast(),
            size_of::<T>() as i32,
        )
    };
    if n == size_of::<T>() as i32 {
        Ok(out)
    } else if n <= 0 {
        Err(io::Error::last_os_error())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "short proc_pidinfo record",
        ))
    }
}
fn sysctl_number(name: &'static [u8]) -> Option<u64> {
    let mut value = 0u64;
    let mut size = size_of::<u64>();
    // Both supported macOS targets are little-endian; hw.logicalcpu is u32, hw.memsize u64.
    let rc = unsafe {
        sysctlbyname(
            name.as_ptr().cast(),
            (&mut value as *mut u64).cast(),
            &mut size,
            ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && matches!(size, 4 | 8)).then_some(value)
}
struct HostPort(u32);
impl HostPort {
    fn get() -> Result<Self, String> {
        let p = unsafe { mach_host_self() };
        if p == 0 {
            Err("host:port_unavailable".to_owned())
        } else {
            Ok(Self(p))
        }
    }
}
impl Drop for HostPort {
    fn drop(&mut self) {
        unsafe {
            mach_port_deallocate(me(), self.0);
        }
    }
}
// task_threads transfers both an out-of-line mapping and one send right per entry,
// including entries skipped by the deadline or caller's result cap.
struct MachThreads {
    ptr: *mut u32,
    count: u32,
}
impl MachThreads {
    fn own() -> Result<Self, String> {
        let mut ptr = ptr::null_mut();
        let mut count = 0;
        mach_ok(
            unsafe { task_threads(me(), &mut ptr, &mut count) },
            "thread_snapshot",
        )?;
        if count != 0 && ptr.is_null() {
            return Err("thread_snapshot:invalid_mach_array".into());
        }
        Ok(Self { ptr, count })
    }
    fn ports(&self) -> &[u32] {
        if self.count == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(self.ptr, self.count as usize) }
        }
    }
}
impl Drop for MachThreads {
    fn drop(&mut self) {
        for &port in self.ports() {
            unsafe {
                mach_port_deallocate(me(), port);
            }
        }
        if !self.ptr.is_null() {
            unsafe {
                mach_vm_deallocate(me(), self.ptr as usize as u64, u64::from(self.count) * 4);
            }
        }
    }
}
fn tid_for(port: u32) -> Result<u64, String> {
    let mut id = [0u64; 3]; // struct thread_identifier_info, six natural_t words.
    let mut count = 6;
    mach_ok(
        unsafe { thread_info(port, THREAD_IDENTIFIER, id.as_mut_ptr().cast(), &mut count) },
        "thread_id",
    )?;
    if count != 6 || id[0] == 0 {
        return Err("thread_id:invalid_record".into());
    }
    Ok(id[0])
}
fn time100(user: u64, sys: u64, numer: u32, denom: u32) -> Option<u64> {
    if denom == 0 || numer == 0 {
        return None;
    }
    let ticks = u128::from(user) + u128::from(sys);
    u64::try_from(ticks * u128::from(numer) / (u128::from(denom) * 100)).ok()
}
fn require_identity(pid: u32, expected: u64) -> Result<(), String> {
    let b: Bsd = info(pid, PID_BSD, 0).map_err(|e| err("process_identity", &e))?;
    if b.pid == pid && birth(b.start_sec, b.start_usec) == Some(expected) {
        Ok(())
    } else {
        Err("process_identity:changed".into())
    }
}
#[derive(Default)]
struct HostTicks {
    last: Option<[u32; 4]>,
    sums: [u64; 4],
}
impl HostTicks {
    fn add(&mut self, now: [u32; 4]) -> (u64, u64) {
        for (i, sum) in self.sums.iter_mut().enumerate() {
            *sum += u64::from(
                self.last
                    .map_or(now[i], |prev| now[i].wrapping_sub(prev[i])),
            );
        }
        self.last = Some(now);
        (self.sums[2], self.sums.iter().sum())
    }
}

pub(super) struct Platform {
    ticks: HostTicks,
    timebase: Timebase,
}
impl Platform {
    pub(super) fn new() -> Self {
        let mut timebase = Timebase::default();
        if unsafe { mach_timebase_info(&mut timebase) } != 0 {
            timebase = Timebase::default();
        }
        Self {
            ticks: HostTicks::default(),
            timebase,
        }
    }
    pub(super) fn cores(&self) -> u32 {
        sysctl_number(b"hw.logicalcpu\0")
            .and_then(|n| n.try_into().ok())
            .unwrap_or(0)
    }
    pub(super) fn host_cpu(&mut self) -> Result<(u64, u64), String> {
        let host = HostPort::get()?;
        let mut cpu = [0u32; 4];
        let mut n = 4;
        mach_ok(
            unsafe { host_statistics(host.0, HOST_CPU, cpu.as_mut_ptr().cast(), &mut n) },
            "host_cpu",
        )?;
        if n != 4 {
            return Err("host_cpu:short_record".into());
        }
        Ok(self.ticks.add(cpu))
    }
    pub(super) fn host_mem(&mut self) -> Result<(u64, u64), String> {
        let total = sysctl_number(b"hw.memsize\0")
            .filter(|n| *n != 0)
            .ok_or("host_memory:memsize_unavailable")?;
        let host = HostPort::get()?;
        let mut v = VmWords([0u32; 64]);
        let mut n = v.0.len() as u32;
        mach_ok(
            unsafe { host_statistics64(host.0, HOST_VM64, v.0.as_mut_ptr().cast(), &mut n) },
            "host_memory",
        )?;
        if n < 4 {
            return Err("host_memory:short_record".into());
        }
        let mut page_size = 0usize;
        mach_ok(
            unsafe { host_page_size(host.0, &mut page_size) },
            "host_page_size",
        )?;
        if page_size == 0 {
            return Err("host_memory:zero_page_size".into());
        }
        // Available approximates free + inactive; speculative is already included in free.
        let pages = u64::from(v.0[0]) + u64::from(v.0[2]);
        let avail = pages
            .checked_mul(page_size as u64)
            .ok_or("host_memory:overflow")?;
        if avail > total {
            return Err("host_memory:inconsistent_page_counts".into());
        }
        Ok((total, avail))
    }
    fn process_record(
        pid: u32,
        b: Bsd,
        cpu_time_100ns: Option<u64>,
    ) -> Result<ProcessInfo, String> {
        let identity = birth(b.start_sec, b.start_usec)
            .filter(|_| b.pid == pid)
            .ok_or("process_identity:invalid_record")?;
        let mut name = ctext(&b.name);
        if name.is_empty() {
            name = ctext(&b.comm);
        }
        Ok(ProcessInfo {
            pid,
            ppid: b.ppid,
            name,
            identity,
            created_100ns: Some(identity),
            cpu_time_100ns,
        })
    }
    pub(super) fn process(&mut self, pid: u32) -> Result<ProcessInfo, String> {
        let data: All = info(pid, PID_TASK_ALL, 0).map_err(|e| err("process_info", &e))?;
        Self::process_record(
            pid,
            data.bsd,
            time100(
                data.task.total_user,
                data.task.total_system,
                self.timebase.numer,
                self.timebase.denom,
            ),
        )
    }
    pub(super) fn snapshot(&mut self, deadline: Instant) -> Result<ProcessSnapshot, String> {
        let estimate = unsafe { proc_listallpids(ptr::null_mut(), 0) };
        if estimate <= 0 {
            return Err(err("process_snapshot", &io::Error::last_os_error()));
        }
        let mut capacity = (estimate as usize).saturating_add(64).min(MAX_PIDS);
        let mut out = ProcessSnapshot {
            processes: Vec::new(),
            issues: Vec::new(),
        };
        let pids = loop {
            if Instant::now() >= deadline {
                return Err("process_snapshot:time_cap".into());
            }
            let mut ids = vec![0i32; capacity];
            let n = unsafe { proc_listallpids(ids.as_mut_ptr().cast(), size_of_val(&*ids) as i32) };
            if n <= 0 {
                return Err(err("process_snapshot", &io::Error::last_os_error()));
            }
            let count = n as usize;
            if count < capacity || capacity == MAX_PIDS {
                if count >= capacity {
                    out.issues.push("process_snapshot:pid_cap".into());
                }
                ids.truncate(count.min(capacity));
                break ids;
            }
            capacity = (capacity * 2).min(MAX_PIDS);
        };
        let mut unreadable = false;
        for pid in pids
            .into_iter()
            .filter(|pid| *pid > 0)
            .map(|pid| pid as u32)
        {
            if Instant::now() >= deadline {
                out.issues.push("process_snapshot:time_cap".into());
                break;
            }
            match info::<Bsd>(pid, PID_BSD, 0) {
                Ok(bsd) => match Self::process_record(pid, bsd, None) {
                    Ok(p) => out.processes.push(p),
                    Err(_) => unreadable = true,
                },
                Err(e) if matches!(e.raw_os_error(), Some(1 | 13)) => {
                    // Restricted foreign-UID processes can still be seen in the tree.
                    // No creation token or counter is guessed; scoped reads fail closed.
                    match info::<ShortBsd>(pid, PID_SHORT_BSD, 0) {
                        Ok(b) if b.pid == pid => out.processes.push(ProcessInfo {
                            pid,
                            ppid: b.ppid,
                            name: ctext(&b.comm),
                            identity: 0,
                            created_100ns: None,
                            cpu_time_100ns: None,
                        }),
                        Err(e) if e.raw_os_error() == Some(3) => (),
                        _ => unreadable = true,
                    }
                }
                Err(e) if e.raw_os_error() == Some(3) => (), // Exited between enumeration and read.
                Err(_) => unreadable = true,
            }
        }
        if unreadable {
            out.issues
                .push("process_snapshot:some_entries_unreadable".into());
        }
        Ok(out)
    }
    pub(super) fn memory(&mut self, pid: u32, identity: u64, deadline: Instant) -> MemoryInfo {
        let mut result = MemoryInfo {
            rss_bytes: None,
            private_commit_bytes: None,
            uss_bytes: None,
            issues: vec![],
        };
        if Instant::now() >= deadline {
            result.issues.push("memory:time_cap".into());
            return result;
        }
        match info::<All>(pid, PID_TASK_ALL, 0) {
            Ok(a)
                if a.bsd.pid == pid
                    && birth(a.bsd.start_sec, a.bsd.start_usec) == Some(identity) =>
            {
                result.rss_bytes = Some(a.task.resident);
                result
                    .issues
                    .push("private_commit:unsupported_on_macos".into());
                result.issues.push("uss:unsupported_on_macos".into());
            }
            Ok(_) => result.issues.push("memory:process_identity_changed".into()),
            Err(e) => result.issues.push(err("memory", &e)),
        }
        result
    }
    pub(super) fn threads(
        &mut self,
        pid: u32,
        identity: u64,
        limit: usize,
        deadline: Instant,
    ) -> Result<ThreadSnapshot, String> {
        if Instant::now() >= deadline {
            return Err("thread_snapshot:time_cap".into());
        }
        require_identity(pid, identity)?;
        // task_threads needs an inspect-capable port. A PID/task-name port does not grant
        // this. Do not request a control task port or return pthread pointers as TIDs.
        if pid != std::process::id() {
            return Err("thread_snapshot:macos_external_inspect_port_unavailable".into());
        }
        let ports = MachThreads::own()?;
        let mut out = ThreadSnapshot {
            threads: Vec::new(),
            issues: Vec::new(),
        };
        if ports.ports().len() > limit {
            out.issues.push("thread_snapshot:cap".into());
        }
        for &port in ports.ports().iter().take(limit) {
            if Instant::now() >= deadline {
                out.issues.push("thread_snapshot:time_cap".into());
                break;
            }
            let tid = match tid_for(port) {
                Ok(t) => t,
                Err(e) => {
                    if !out.issues.contains(&e) {
                        out.issues.push(e);
                    }
                    continue;
                }
            };
            let detail = info::<Thread>(pid, PID_THREAD_ID, tid);
            let sampled_at = Instant::now();
            let mut issues = vec!["thread_created:unavailable_on_macos".into()];
            let (name, cpu_time_100ns) = match detail {
                Ok(t) => {
                    let s = ctext(&t.name);
                    (
                        (!s.is_empty()).then_some(s),
                        time100(t.user_ns, t.system_ns, 1, 1),
                    )
                }
                Err(e) => {
                    issues.push(err("thread_info", &e));
                    (None, None)
                }
            };
            out.threads.push(ThreadInfo {
                tid,
                name,
                identity: Some(tid),
                created_100ns: None,
                cpu_time_100ns,
                sampled_at,
                issues,
            });
        }
        require_identity(pid, identity)?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    #[test]
    fn counters_respect_timebase_and_epoch() {
        assert_eq!(time100(24, 24, 125, 3), Some(20));
        assert_eq!(time100(1000, 500, 1, 1), Some(15));
        assert_eq!(time100(1, 1, 1, 0), None);
        assert_eq!(birth(1, 8), Some(FILETIME_EPOCH + 10_000_080));
        assert_eq!(birth(1, 1_000_000), None);
        let mut ticks = HostTicks::default();
        let (_, before) = ticks.add([u32::MAX, 10, 30, 0]);
        let (idle, after) = ticks.add([1, 12, 35, 0]);
        assert_eq!((idle, after - before), (35, 9));
    }
    #[test]
    fn live_self_has_real_thread_id_rss_and_native_host_metrics() {
        extern "C" {
            fn pthread_threadid_np(thread: *mut c_void, tid: *mut u64) -> i32;
        }
        let mut tid = 0;
        assert_eq!(unsafe { pthread_threadid_np(ptr::null_mut(), &mut tid) }, 0);
        let mut os = Platform::new();
        let deadline = Instant::now() + Duration::from_secs(8);
        assert!(os.cores() > 0);
        assert!(os.host_cpu().unwrap().1 > 0);
        let (total, avail) = os.host_mem().unwrap();
        assert!(total > 0 && avail <= total);
        let pid = std::process::id();
        let p = os.process(pid).unwrap();
        assert!(p.cpu_time_100ns.is_some() && p.created_100ns.is_some());
        let m = os.memory(pid, p.identity, deadline);
        assert!(m.rss_bytes.is_some_and(|v| v > 0) && m.uss_bytes.is_none());
        let all = os.threads(pid, p.identity, 4096, deadline).unwrap();
        assert!(all
            .threads
            .iter()
            .any(|t| t.tid == tid && t.cpu_time_100ns.is_some() && t.created_100ns.is_none()));
        assert!(os.threads(pid, p.identity ^ 1, 10, deadline).is_err());
        assert!(os.memory(pid, p.identity ^ 1, deadline).rss_bytes.is_none());
        assert!(os
            .snapshot(deadline)
            .unwrap()
            .processes
            .iter()
            .any(|p| p.pid == pid));
    }
}
