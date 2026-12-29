//! Small read-only Win32 API boundary. All handles live in RAII wrappers.
use std::{
    ffi::{c_char, c_void},
    mem::{size_of, zeroed},
    ptr::null_mut,
    sync::OnceLock,
};
type H = *mut c_void;
#[repr(C)]
#[derive(Default, Copy, Clone)]
struct Filetime {
    low: u32,
    high: u32,
}
impl Filetime {
    fn value(self) -> u64 {
        (self.high as u64) << 32 | self.low as u64
    }
}
#[repr(C)]
struct PE {
    size: u32,
    usage: u32,
    pid: u32,
    heap: usize,
    module: u32,
    threads: u32,
    parent: u32,
    priority: i32,
    flags: u32,
    name: [u16; 260],
}
#[repr(C)]
struct TE {
    size: u32,
    usage: u32,
    tid: u32,
    owner: u32,
    priority: i32,
    delta: i32,
    flags: u32,
}
#[repr(C)]
struct Mem {
    length: u32,
    load: u32,
    total: u64,
    avail: u64,
    total_page: u64,
    avail_page: u64,
    total_va: u64,
    avail_va: u64,
    extended: u64,
}
#[repr(C)]
struct Pmem {
    cb: u32,
    faults: u32,
    peak: usize,
    working: usize,
    peak_paged: usize,
    paged: usize,
    peak_nonpaged: usize,
    nonpaged: usize,
    pagefile: usize,
    peak_pagefile: usize,
    private: usize,
}
#[repr(C)]
struct SysInfo {
    arch: u32,
    page: u32,
    min: *mut c_void,
    max: *mut c_void,
    mask: usize,
    count: u32,
    typ: u32,
    gran: u32,
    level: u16,
    rev: u16,
}
#[link(name = "kernel32")]
extern "system" {
    fn CloseHandle(h: H) -> i32;
    fn GetLastError() -> u32;
    fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> H;
    fn Process32FirstW(h: H, p: *mut PE) -> i32;
    fn Process32NextW(h: H, p: *mut PE) -> i32;
    fn Thread32First(h: H, p: *mut TE) -> i32;
    fn Thread32Next(h: H, p: *mut TE) -> i32;
    fn OpenProcess(a: u32, inherit: i32, pid: u32) -> H;
    fn OpenThread(a: u32, inherit: i32, tid: u32) -> H;
    fn GetProcessTimes(
        h: H,
        c: *mut Filetime,
        e: *mut Filetime,
        k: *mut Filetime,
        u: *mut Filetime,
    ) -> i32;
    fn GetThreadTimes(
        h: H,
        c: *mut Filetime,
        e: *mut Filetime,
        k: *mut Filetime,
        u: *mut Filetime,
    ) -> i32;
    fn WaitForSingleObject(h: H, millis: u32) -> u32;
    fn GetSystemTimePreciseAsFileTime(out: *mut Filetime);
    fn GetProcessIdOfThread(h: H) -> u32;
    fn GetModuleHandleW(name: *const u16) -> H;
    fn GetProcAddress(module: H, name: *const c_char) -> H;
    fn LocalFree(h: H) -> H;
    fn GetSystemTimes(i: *mut Filetime, k: *mut Filetime, u: *mut Filetime) -> i32;
    fn GlobalMemoryStatusEx(m: *mut Mem) -> i32;
    fn GetActiveProcessorCount(group: u16) -> u32;
    fn GetSystemInfo(p: *mut SysInfo);
}
#[link(name = "psapi")]
extern "system" {
    fn GetProcessMemoryInfo(p: H, c: *mut Pmem, len: u32) -> i32;
    fn QueryWorkingSet(h: H, buf: *mut c_void, len: u32) -> i32;
}
pub struct Handle(H);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}
fn err(prefix: &str) -> String {
    format!("{prefix}:win32_{}", unsafe { GetLastError() })
}
// Process and thread objects become signaled when they exit, independently of their
// exit code (259 is also a valid application-defined exit code).
const SYNCHRONIZE: u32 = 0x0010_0000;
pub fn open(pid: u32, mem: bool) -> Result<Handle, String> {
    let h = unsafe { OpenProcess(SYNCHRONIZE | if mem { 0x0410 } else { 0x1000 }, 0, pid) };
    if h.is_null() {
        Err(err("open_process"))
    } else {
        Ok(Handle(h))
    }
}
pub fn thread(pid: u32, tid: u32) -> Result<Handle, String> {
    let h = unsafe { OpenThread(SYNCHRONIZE | 0x0800, 0, tid) };
    if h.is_null() {
        return Err(err("open_thread"));
    }
    let h = Handle(h);
    if unsafe { GetProcessIdOfThread(h.0) } != pid {
        return Err("thread_owner_changed".into());
    }
    Ok(h)
}
pub fn times(h: &Handle, thr: bool) -> Result<(u64, u64), String> {
    unsafe {
        let (mut c, mut e, mut k, mut u) = (
            Filetime::default(),
            Filetime::default(),
            Filetime::default(),
            Filetime::default(),
        );
        let f = if thr { GetThreadTimes } else { GetProcessTimes };
        if f(h.0, &mut c, &mut e, &mut k, &mut u) == 0 {
            return Err(err("times"));
        }
        // Do not inspect the exit FILETIME of a running object or confuse
        // STILL_ACTIVE with an application-defined exit code of 259.
        match WaitForSingleObject(h.0, 0) {
            258 => {}                               // WAIT_TIMEOUT: live at the check
            0 => return Err("exited".into()),       // WAIT_OBJECT_0
            0xffff_ffff => return Err(err("wait")), // WAIT_FAILED
            code => return Err(format!("wait:unexpected_{code}")),
        }
        Ok((c.value(), k.value() + u.value()))
    }
}
type ThreadDescription = unsafe extern "system" fn(H, *mut *mut u16) -> i32;
static THREAD_DESCRIPTION: OnceLock<Option<ThreadDescription>> = OnceLock::new();
fn resolve_thread_description() -> Option<ThreadDescription> {
    // Win10 1607/Server 2016 export this only via KernelBase.dll; on
    // other builds it may be unavailable. Resolve only already-loaded
    // system modules so absence of the optional API never prevents startup.
    for module in ["KernelBase.dll", "kernel32.dll"] {
        let wide: Vec<u16> = module.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let h = GetModuleHandleW(wide.as_ptr());
            if !h.is_null() {
                let address = GetProcAddress(h, c"GetThreadDescription".as_ptr());
                if !address.is_null() {
                    return Some(std::mem::transmute::<H, ThreadDescription>(address));
                }
            }
        }
    }
    None
}
pub fn thread_name(h: &Handle) -> Option<String> {
    let describe = (*THREAD_DESCRIPTION.get_or_init(resolve_thread_description))?;
    unsafe {
        let mut ptr = null_mut();
        if describe(h.0, &mut ptr) < 0 || ptr.is_null() {
            return None;
        }
        let mut len = 0;
        while len < 1024 && *ptr.add(len) != 0 {
            len += 1
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
        LocalFree(ptr.cast());
        (!s.is_empty()).then_some(s)
    }
}
pub fn cores() -> u32 {
    unsafe { GetActiveProcessorCount(0xffff) }
}
pub fn host_cpu() -> Result<(u64, u64), String> {
    unsafe {
        let (mut i, mut k, mut u) = (
            Filetime::default(),
            Filetime::default(),
            Filetime::default(),
        );
        if GetSystemTimes(&mut i, &mut k, &mut u) == 0 {
            return Err(err("host_cpu"));
        }
        Ok((i.value(), k.value() + u.value()))
    }
}
pub fn host_mem() -> Result<(u64, u64), String> {
    unsafe {
        let mut m: Mem = zeroed();
        m.length = size_of::<Mem>() as u32;
        if GlobalMemoryStatusEx(&mut m) == 0 {
            Err(err("host_memory"))
        } else {
            Ok((m.total, m.avail))
        }
    }
}
pub fn rss(h: &Handle) -> Result<(u64, u64), String> {
    unsafe {
        let mut m: Pmem = zeroed();
        m.cb = size_of::<Pmem>() as u32;
        let cb = m.cb;
        if GetProcessMemoryInfo(h.0, &mut m, cb) == 0 {
            Err(err("memory_info"))
        } else {
            Ok((m.working as u64, m.private as u64))
        }
    }
}
pub fn page_size() -> u64 {
    unsafe {
        let mut s: SysInfo = zeroed();
        GetSystemInfo(&mut s);
        s.page as u64
    }
}
// The working-set API returns a count followed by ULONG_PTR bitfields.
// Private pages and shareable pages resident in only this process count towards USS.
pub fn uss(h: &Handle, rss: u64, page: u64) -> Result<u64, String> {
    if page == 0 {
        return Err("uss_page_size".into());
    }
    let mut words = (rss / page + 1024).max(2048);
    const MAX_WORDS: u64 = 2_097_152;
    for _ in 0..3 {
        if words > MAX_WORDS {
            return Err("uss_work_limit".into());
        }
        let mut b = vec![0usize; words as usize];
        let ok = unsafe {
            QueryWorkingSet(
                h.0,
                b.as_mut_ptr().cast(),
                (b.len() * size_of::<usize>()) as u32,
            )
        };
        if ok != 0 {
            let n = b[0];
            if n >= b.len() {
                return Err("uss_unstable".into());
            }
            return Ok(b[1..1 + n]
                .iter()
                .filter(|v| (**v & 0x100) == 0 || ((**v >> 5) & 7) <= 1)
                .count() as u64
                * page);
        }
        let code = unsafe { GetLastError() };
        if code != 24 && code != 122 {
            return Err(format!("uss:win32_{code}"));
        }
        words = (words * 2).max(b[0] as u64 + 1024)
    }
    Err("uss_unstable".into())
}
#[derive(Clone)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
}
pub struct Snapshot {
    pub cutoff_100ns: u64,
    pub procs: Vec<Proc>,
    pub tids: Vec<(u32, u32)>,
    pub issues: Vec<String>,
}
pub fn snapshot(want_threads: bool) -> Result<Snapshot, String> {
    unsafe {
        // Fence the snapshot: a handle born afterwards may refer to a recycled PID/TID.
        let mut cutoff = Filetime::default();
        GetSystemTimePreciseAsFileTime(&mut cutoff);
        let handle = CreateToolhelp32Snapshot(2 | if want_threads { 4 } else { 0 }, 0);
        if handle as isize == -1 {
            return Err(err("snapshot"));
        }
        let h = Handle(handle);
        let mut out = Snapshot {
            cutoff_100ns: cutoff.value(),
            procs: vec![],
            tids: vec![],
            issues: vec![],
        };
        let mut p: PE = zeroed();
        p.size = size_of::<PE>() as u32;
        let mut ok = Process32FirstW(h.0, &mut p);
        while ok != 0 {
            let len = p.name.iter().position(|x| *x == 0).unwrap_or(p.name.len());
            out.procs.push(Proc {
                pid: p.pid,
                ppid: p.parent,
                name: String::from_utf16_lossy(&p.name[..len]),
            });
            if out.procs.len() >= 32768 {
                out.issues.push("process_snapshot_limit".into());
                break;
            }
            ok = Process32NextW(h.0, &mut p)
        }
        if ok == 0 && GetLastError() != 18 {
            out.issues.push(err("process_snapshot"))
        }
        if want_threads {
            let mut t: TE = zeroed();
            t.size = size_of::<TE>() as u32;
            let mut ok = Thread32First(h.0, &mut t);
            while ok != 0 {
                out.tids.push((t.owner, t.tid));
                if out.tids.len() >= 262144 {
                    out.issues.push("thread_snapshot_limit".into());
                    break;
                }
                ok = Thread32Next(h.0, &mut t)
            }
            if ok == 0 && GetLastError() != 18 {
                out.issues.push(err("thread_snapshot"))
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn process_exit_code_259_is_not_alive() {
        use std::{
            io::Read,
            process::{Command, Stdio},
        };
        const CHILD: &str = "AHAO_MONITOR_TEST_EXIT_259";
        if std::env::var_os(CHILD).is_some() {
            // Wait for the parent to open a live handle, then exit with 259.
            let _ = std::io::stdin().read_exact(&mut [0]);
            std::process::exit(259);
        }
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "win::native::tests::process_exit_code_259_is_not_alive",
            ])
            .env(CHILD, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let h = open(child.id(), false).unwrap();
        assert!(times(&h, false).is_ok());
        drop(child.stdin.take());
        assert_eq!(child.wait().unwrap().code(), Some(259));
        // Keep the handle after exit: the object and its exit code remain
        // queryable, but it is no longer a live process.
        assert_eq!(times(&h, false), Err("exited".into()));
    }
    #[test]
    fn thread_exit_code_259_is_not_alive() {
        #[link(name = "kernel32")]
        extern "system" {
            fn CreateThread(
                attributes: H,
                stack_size: usize,
                start: unsafe extern "system" fn(H) -> u32,
                parameter: H,
                flags: u32,
                tid: *mut u32,
            ) -> H;
        }
        unsafe extern "system" fn exit_259(_: H) -> u32 {
            259
        }
        unsafe {
            let mut tid = 0;
            let h = CreateThread(null_mut(), 0, exit_259, null_mut(), 0, &mut tid);
            assert!(!h.is_null());
            let h = Handle(h);
            assert_eq!(WaitForSingleObject(h.0, 10_000), 0);
            assert_eq!(times(&h, true), Err("exited".into()));
        }
    }
}
