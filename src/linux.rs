//! Linux procfs adapter. Only kernel metric files are read (never cmdline/environ).
use super::{MemoryInfo, ProcessInfo, ProcessSnapshot, ThreadInfo, ThreadSnapshot};
use std::{
    collections::BTreeSet,
    ffi::{CStr, CString, OsStr},
    fs::{self, File},
    io::{self, BufRead, BufReader, Read},
    mem::MaybeUninit,
    os::{
        fd::{AsRawFd, FromRawFd, IntoRawFd},
        unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    },
    path::Path,
    time::Instant,
};

const FILETIME_1970: u64 = 116_444_736_000_000_000;
const UNITS: u64 = 10_000_000;
const MAX_PIDS: usize = 65_536;
const SMALL_FILE: usize = 64 * 1024;
// smaps_rollup is short to read but the kernel must walk the address space once.
// Skip expensive walks (return unknown USS); never fall back to parsing full smaps.
const ROLLUP_RSS_LIMIT: u64 = 256 * 1024 * 1024;
const ROLLUP_VSIZE_LIMIT: u64 = 8 * 1024 * 1024 * 1024;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid procfs metric")
}

fn reason(err: &io::Error) -> &'static str {
    match err.kind() {
        io::ErrorKind::NotFound => "not_found",
        io::ErrorKind::PermissionDenied => "access_denied",
        io::ErrorKind::InvalidData => "invalid_data",
        _ => "io_error",
    }
}

// Keep all process lookups on the *same* procfs descriptor used for namespace
// verification. A later mount/path replacement must not silently rebind numeric PIDs.
struct ProcRoot(File);

impl ProcRoot {
    fn open(path: &Path) -> io::Result<Self> {
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .map(Self)
    }

    fn is_procfs(&self) -> bool {
        let mut s = MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: s is writable for the native statfs; read it only on success.
        unsafe {
            libc::fstatfs(self.0.as_raw_fd(), s.as_mut_ptr()) == 0
                && s.assume_init().f_type as u64 == 0x9fa0 // PROC_SUPER_MAGIC
        }
    }

    fn open_relative(&self, path: &str, flags: libc::c_int) -> io::Result<File> {
        // Paths are internally generated procfs metric names, never external paths.
        let name = CString::new(path).map_err(|_| invalid())?;
        let fd = unsafe {
            libc::openat(
                self.0.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | flags,
            )
        };
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            // SAFETY: successful openat returned a new owned descriptor.
            Ok(unsafe { File::from_raw_fd(fd) })
        }
    }

    fn bounded(&self, path: &str, max: usize) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.open_relative(path, 0)?
            .take(max as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > max {
            return Err(invalid());
        }
        Ok(bytes)
    }

    fn entries(&self, path: &str) -> io::Result<Dir> {
        let file = self.open_relative(path, libc::O_DIRECTORY)?;
        // SAFETY: readable directory FD; ownership transfers only on success.
        let raw = unsafe { libc::fdopendir(file.as_raw_fd()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let _ = file.into_raw_fd();
        Ok(Dir { raw, done: false })
    }
}

struct Dir {
    raw: *mut libc::DIR,
    done: bool,
}

impl Iterator for Dir {
    type Item = io::Result<Option<u32>>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        // SAFETY: readdir is called exclusively on this owned directory stream;
        // consume d_name before the next call and access thread-local errno.
        unsafe {
            let errno = libc::__errno_location();
            *errno = 0;
            let e = libc::readdir(self.raw);
            if e.is_null() {
                self.done = true;
                return (*errno != 0).then(|| Err(io::Error::from_raw_os_error(*errno)));
            }
            let name = OsStr::from_bytes(CStr::from_ptr((*e).d_name.as_ptr()).to_bytes());
            Some(Ok(number_entry(name)))
        }
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        // SAFETY: the successful fdopendir transferred ownership to raw.
        unsafe {
            libc::closedir(self.raw);
        }
    }
}

const NAMESPACE_MISMATCH: &str = "process:procfs_pid_namespace_mismatch";
const NAMESPACE_UNVERIFIED: &str = "process:procfs_pid_namespace_unverified";

fn proc_namespace(root: &ProcRoot, expected: u32) -> Result<(), &'static str> {
    let own = root
        .bounded("self/stat", 8192)
        .map_err(|_| NAMESPACE_UNVERIFIED)?;
    let left = own
        .iter()
        .position(|&b| b == b'(')
        .ok_or(NAMESPACE_UNVERIFIED)?;
    if left < 2 || own[left - 1] != b' ' {
        return Err(NAMESPACE_UNVERIFIED);
    }
    let visible = unsigned(&own[..left - 1]).map_err(|_| NAMESPACE_UNVERIFIED)?;
    if visible != u64::from(expected) {
        return Err(NAMESPACE_MISMATCH);
    }
    stat(&own, expected).map_err(|_| NAMESPACE_UNVERIFIED)?;

    // Linux >= 4.1 exposes all TGIDs beginning at the procfs mount's PID
    // namespace and proceeding through nested namespaces. PID numbers alone
    // can coincide across namespaces; require exactly one matching NStgid.
    let status = root
        .bounded("self/status", SMALL_FILE)
        .map_err(|_| NAMESPACE_UNVERIFIED)?;
    let raw = status
        .split(|&b| b == b'\n')
        .find_map(|line| line.strip_prefix(b"NStgid:"))
        .ok_or(NAMESPACE_UNVERIFIED)?;
    let mut ids = raw
        .split(|b| b.is_ascii_whitespace())
        .filter(|b| !b.is_empty());
    let id = unsigned(ids.next().ok_or(NAMESPACE_UNVERIFIED)?).map_err(|_| NAMESPACE_UNVERIFIED)?;
    if id != u64::from(expected) || ids.next().is_some() {
        return Err(NAMESPACE_MISMATCH);
    }
    Ok(())
}

fn unsigned(b: &[u8]) -> io::Result<u64> {
    std::str::from_utf8(b)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or_else(invalid)
}

fn number_entry(name: &OsStr) -> Option<u32> {
    let n = name.to_str()?;
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse().ok().filter(|n| *n != 0)
}

struct Stat {
    id: u32,
    ppid: u32,
    name: String,
    start: u64,
    cpu: u64,
    vsize: u64,
    rss_pages: Option<u64>,
}

fn stat(bytes: &[u8], expected: u32) -> io::Result<Stat> {
    // comm is bytes between the FIRST '(' and LAST ')', may include spaces,
    // closing parens, LF, or non-UTF8. Never split stat into input lines.
    let l = bytes.iter().position(|&b| b == b'(').ok_or_else(invalid)?;
    let r = bytes.iter().rposition(|&b| b == b')').ok_or_else(invalid)?;
    if l < 2 || bytes[l - 1] != b' ' || r <= l || bytes.get(r + 1) != Some(&b' ') {
        return Err(invalid());
    }
    let id = u32::try_from(unsigned(&bytes[..l - 1])?).map_err(|_| invalid())?;
    if id != expected {
        return Err(invalid());
    }
    let mut fields = bytes[r + 2..]
        .split(|b| b.is_ascii_whitespace())
        .filter(|s| !s.is_empty());
    let state = fields.next().ok_or_else(invalid)?;
    if matches!(state, b"Z" | b"X" | b"x") {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    if state.len() != 1 {
        return Err(invalid());
    }
    let ppid =
        u32::try_from(unsigned(fields.next().ok_or_else(invalid)?)?).map_err(|_| invalid())?;
    // After ppid (field 4), skip fields 5..13, then read utime/stime (14,15).
    let user = unsigned(fields.nth(9).ok_or_else(invalid)?)?;
    let sys = unsigned(fields.next().ok_or_else(invalid)?)?;
    let start = unsigned(fields.nth(6).ok_or_else(invalid)?)?; // field 22
    let vsize = unsigned(fields.next().ok_or_else(invalid)?)?;
    let rss = fields.next().ok_or_else(invalid)?;
    Ok(Stat {
        id,
        ppid,
        name: String::from_utf8_lossy(&bytes[l + 1..r]).into_owned(),
        start,
        cpu: user.checked_add(sys).ok_or_else(invalid)?,
        vsize,
        rss_pages: unsigned(rss).ok(),
    })
}

fn sysconf(which: libc::c_int) -> Option<u64> {
    // SAFETY: sysconf takes only a documented POSIX constant; no pointers involved.
    let n = unsafe { libc::sysconf(which) };
    (n > 0).then_some(n as u64)
}

fn to_100ns(ticks: u64, hz: Option<u64>) -> Option<u64> {
    let hz = hz.filter(|&n| n > 0)?;
    u64::try_from(u128::from(ticks) * u128::from(UNITS) / u128::from(hz)).ok()
}

fn cpu_line(line: &[u8]) -> io::Result<(u64, u64)> {
    let mut fields = line
        .split(|b| b.is_ascii_whitespace())
        .filter(|s| !s.is_empty());
    if fields.next() != Some(&b"cpu"[..]) {
        return Err(invalid());
    }
    let mut values = [0; 8];
    let mut count = 0;
    for field in fields.take(8) {
        values[count] = unsigned(field)?;
        count += 1;
    }
    if count < 4 {
        return Err(invalid());
    }
    // guest and guest_nice are already included in user/nice. iowait isn't busy CPU.
    let total = values
        .iter()
        .try_fold(0u64, |sum, n| sum.checked_add(*n))
        .ok_or_else(invalid)?;
    Ok((values[3].checked_add(values[4]).ok_or_else(invalid)?, total))
}

fn kb(bytes: &[u8], label: &[u8]) -> Option<u64> {
    let line = bytes
        .split(|b| *b == b'\n')
        .find_map(|line| line.strip_prefix(label))?;
    let mut fields = line
        .split(|b| b.is_ascii_whitespace())
        .filter(|s| !s.is_empty());
    let n = unsigned(fields.next()?).ok()?;
    if fields.next()? != b"kB" || fields.next().is_some() {
        return None;
    }
    n.checked_mul(1024)
}

fn parse_uss(bytes: &[u8]) -> Option<u64> {
    let private = kb(bytes, b"Private_Clean:")?.checked_add(kb(bytes, b"Private_Dirty:")?)?;
    // CONFIG_HUGETLB_PAGE kernels can account private huge pages separately.
    if bytes
        .split(|b| *b == b'\n')
        .any(|line| line.starts_with(b"Private_Hugetlb:"))
    {
        private.checked_add(kb(bytes, b"Private_Hugetlb:")?)
    } else {
        Some(private)
    }
}

pub(super) struct Platform {
    root: Option<ProcRoot>,
    // The root descriptor pins the mount; the running process cannot change
    // its own PID namespace (setns/unshare only affect future children).
    pid_namespace: Result<(), &'static str>,
    hz: Option<u64>,
    page_size: Option<u64>,
    boot_100ns: Option<u64>,
}

impl Platform {
    pub(super) fn new() -> Self {
        let root = ProcRoot::open(Path::new("/proc"))
            .ok()
            .filter(ProcRoot::is_procfs);
        let pid_namespace = root
            .as_ref()
            .ok_or(NAMESPACE_UNVERIFIED)
            .and_then(|r| proc_namespace(r, std::process::id()));
        // btime is seconds since the Unix epoch; stat start times are boot-relative ticks.
        let boot_100ns = root
            .as_ref()
            .and_then(|r| r.bounded("stat", 8 * 1024 * 1024).ok())
            .and_then(|b| {
                b.split(|v| *v == b'\n')
                    .find_map(|l| l.strip_prefix(b"btime ").and_then(|s| unsigned(s).ok()))
            })
            .and_then(|v| v.checked_mul(UNITS))
            .and_then(|v| FILETIME_1970.checked_add(v));
        Self {
            root,
            pid_namespace,
            hz: sysconf(libc::_SC_CLK_TCK),
            page_size: sysconf(libc::_SC_PAGESIZE),
            boot_100ns,
        }
    }

    fn root(&self) -> io::Result<&ProcRoot> {
        self.root
            .as_ref()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    }

    fn pid_scope(&self) -> Result<(), String> {
        self.pid_namespace.map_err(str::to_string)
    }

    pub(super) fn cores(&self) -> u32 {
        sysconf(libc::_SC_NPROCESSORS_ONLN)
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0)
    }

    pub(super) fn host_cpu(&mut self) -> Result<(u64, u64), String> {
        (|| -> io::Result<_> {
            // Read only aggregate line each sample, not the full interrupt/CPU inventory.
            let reader = BufReader::new(self.root()?.open_relative("stat", 0)?.take(4096));
            let line = reader.split(b'\n').next().ok_or_else(invalid)??;
            cpu_line(&line)
        })()
        .map_err(|e| format!("host_cpu:{}", reason(&e)))
    }

    pub(super) fn host_mem(&mut self) -> Result<(u64, u64), String> {
        (|| -> io::Result<_> {
            let b = self.root()?.bounded("meminfo", SMALL_FILE)?;
            let total = kb(&b, b"MemTotal:").ok_or_else(invalid)?;
            let avail = kb(&b, b"MemAvailable:")
                .filter(|&v| v <= total && total > 0)
                .ok_or_else(invalid)?;
            Ok((total, avail))
        })()
        .map_err(|e| format!("host_memory:{}", reason(&e)))
    }

    fn read_stat(&self, pid: u32) -> io::Result<Stat> {
        stat(&self.root()?.bounded(&format!("{pid}/stat"), 8192)?, pid)
    }

    fn created(&self, start: u64) -> Option<u64> {
        self.boot_100ns?.checked_add(to_100ns(start, self.hz)?)
    }

    fn info(&self, s: Stat) -> ProcessInfo {
        ProcessInfo {
            pid: s.id,
            ppid: s.ppid,
            identity: s.start,
            created_100ns: self.created(s.start),
            cpu_time_100ns: to_100ns(s.cpu, self.hz),
            name: s.name,
        }
    }

    pub(super) fn process(&mut self, pid: u32) -> Result<ProcessInfo, String> {
        self.pid_scope()?;
        self.read_stat(pid)
            .map(|s| self.info(s))
            .map_err(|e| format!("process:{}", reason(&e)))
    }

    pub(super) fn snapshot(&mut self, deadline: Instant) -> Result<ProcessSnapshot, String> {
        self.pid_scope()?;
        let dir = self
            .root()
            .and_then(|r| r.entries("."))
            .map_err(|e| format!("process_snapshot:{}", reason(&e)))?;
        let mut processes = Vec::new();
        let mut issues = BTreeSet::new();
        for entry in dir {
            if Instant::now() >= deadline {
                issues.insert("process_snapshot:deadline");
                break;
            }
            let entry = match entry {
                Ok(e) => e,
                Err(_) => {
                    issues.insert("process_snapshot:partial");
                    continue;
                }
            };
            let Some(pid) = entry else {
                continue;
            };
            if processes.len() >= MAX_PIDS {
                issues.insert("process_snapshot:limit");
                break;
            }
            match self.read_stat(pid) {
                Ok(s) => processes.push(self.info(s)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {} // already exited/zombie
                Err(_) => {
                    issues.insert("process_snapshot:partial");
                }
            }
        }
        Ok(ProcessSnapshot {
            processes,
            issues: issues.into_iter().map(str::to_string).collect(),
        })
    }

    fn checked(&self, pid: u32, identity: u64) -> Result<Stat, String> {
        self.pid_scope()?;
        let stat = self
            .read_stat(pid)
            .map_err(|e| format!("process:{}", reason(&e)))?;
        if stat.start != identity {
            return Err("process:identity_changed".into());
        }
        Ok(stat)
    }

    pub(super) fn memory(&mut self, pid: u32, identity: u64, deadline: Instant) -> MemoryInfo {
        let blank = |issue: String| MemoryInfo {
            rss_bytes: None,
            private_commit_bytes: None,
            uss_bytes: None,
            issues: vec![issue],
        };
        if Instant::now() >= deadline {
            return blank("memory:deadline".into());
        }
        let s = match self.checked(pid, identity) {
            Ok(s) => s,
            Err(e) => return blank(e),
        };
        let mut info = MemoryInfo {
            rss_bytes: s.rss_pages.and_then(|p| p.checked_mul(self.page_size?)),
            private_commit_bytes: None,
            uss_bytes: None,
            issues: vec!["private_commit:unsupported".into()],
        };
        if Instant::now() >= deadline {
            info.issues.push("uss:deadline".into());
        } else if info.rss_bytes.is_none_or(|n| n > ROLLUP_RSS_LIMIT)
            || s.vsize > ROLLUP_VSIZE_LIMIT
        {
            info.issues.push("uss:cost_limit".into());
        } else {
            let file = format!("{pid}/smaps_rollup");
            match self.root().and_then(|r| r.bounded(&file, SMALL_FILE)) {
                Ok(b) => {
                    if let Some(rss) = kb(&b, b"Rss:") {
                        info.rss_bytes = Some(rss);
                    }
                    info.uss_bytes = parse_uss(&b);
                    if info.uss_bytes.is_none() {
                        info.issues.push("uss:invalid_data".into());
                    }
                }
                Err(e) => info.issues.push(format!("uss:{}", reason(&e))),
            }
        }
        if info.rss_bytes.is_none() {
            info.issues.push("rss:unavailable".into());
        }
        // Reads using multiple paths may straddle exit and PID reuse. Never attribute
        // the replacement process's rollup/RSS to the process we were asked to sample.
        if let Err(e) = self.checked(pid, identity) {
            return blank(e);
        }
        info
    }

    pub(super) fn threads(
        &mut self,
        pid: u32,
        identity: u64,
        limit: usize,
        deadline: Instant,
    ) -> Result<ThreadSnapshot, String> {
        if Instant::now() >= deadline {
            return Err("threads:deadline".into());
        }
        self.checked(pid, identity)?;
        let dir = format!("{pid}/task");
        let root = self.root().map_err(|e| format!("threads:{}", reason(&e)))?;
        let entries = root
            .entries(&dir)
            .map_err(|e| format!("threads:{}", reason(&e)))?;
        let mut threads = Vec::new();
        let mut issues = BTreeSet::new();
        for entry in entries {
            if Instant::now() >= deadline {
                issues.insert("threads:deadline");
                break;
            }
            let entry = match entry {
                Ok(e) => e,
                Err(_) => {
                    issues.insert("threads:partial");
                    continue;
                }
            };
            let Some(tid) = entry else {
                continue;
            };
            if threads.len() >= limit {
                issues.insert("threads:limit");
                break;
            }
            match root
                .bounded(&format!("{dir}/{tid}/stat"), 8192)
                .and_then(|b| stat(&b, tid))
            {
                Ok(s) => {
                    let sampled_at = Instant::now();
                    let created_100ns = self.created(s.start);
                    let cpu_time_100ns = to_100ns(s.cpu, self.hz);
                    let mut metric_issues = Vec::new();
                    if created_100ns.is_none() {
                        metric_issues.push("thread_created:unavailable".into());
                    }
                    if cpu_time_100ns.is_none() {
                        metric_issues.push("thread_cpu:unavailable".into());
                    }
                    threads.push(ThreadInfo {
                        tid: u64::from(tid),
                        name: Some(s.name),
                        identity: Some(s.start),
                        created_100ns,
                        cpu_time_100ns,
                        issues: metric_issues,
                        sampled_at,
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    issues.insert("threads:vanished");
                }
                Err(_) => {
                    issues.insert("threads:partial");
                }
            }
        }
        self.checked(pid, identity)?;
        threads.sort_unstable_by_key(|t| t.tid);
        Ok(ThreadSnapshot {
            threads,
            issues: issues.into_iter().map(str::to_string).collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    fn sample(id: u32, name: &str, state: &str, start: u64) -> String {
        // Linux /proc/[pid]/stat fields 1..24.
        format!("{id} ({name}) {state} 17 1 1 0 -1 0 0 0 0 0 11 19 0 0 20 0 2 0 {start} 8192 3\n")
    }

    #[test]
    fn nested_parens_whitespace_byte_names_and_ticks_are_unambiguous() {
        let s = stat(sample(18, "(worker) \n)", "S", 909).as_bytes(), 18).unwrap();
        assert_eq!(s.name, "(worker) \n)");
        assert_eq!(
            (s.ppid, s.cpu, s.start, s.vsize, s.rss_pages),
            (17, 30, 909, 8192, Some(3))
        );
        let s = stat(
            &sample(19, "x", "R", 1)
                .into_bytes()
                .into_iter()
                .map(|b| if b == b'x' { 0xff } else { b })
                .collect::<Vec<_>>(),
            19,
        )
        .unwrap();
        assert_eq!(s.name, "\u{fffd}");
        assert!(stat(sample(18, "gone", "Z", 9).as_bytes(), 18).is_err());
        assert!(stat(sample(18, "wrong pid", "R", 9).as_bytes(), 17).is_err());
        assert_eq!(to_100ns(1, Some(100)), Some(100_000));
        assert_eq!(to_100ns(u64::MAX, Some(100)), None);
        assert_eq!(to_100ns(1, None), None);
    }

    #[test]
    fn host_ticks_exclude_guest_and_memory_units_are_checked() {
        assert_eq!(
            cpu_line(b"cpu 100 10 20 50 7 3 2 8 60 5\n").unwrap(),
            (57, 200)
        );
        assert_eq!(cpu_line(b"cpu 1 2 3 4\n").unwrap(), (4, 10));
        assert!(cpu_line(b"cpu0 1 2 3 4\n").is_err());
        assert!(cpu_line(b"cpu 1 xx 3 4\n").is_err());
        assert_eq!(kb(b"MemTotal: 20 MB\n", b"MemTotal:"), None);
        assert_eq!(
            kb(b"MemTotal: 18446744073709551615 kB\n", b"MemTotal:"),
            None
        );
        assert_eq!(
            parse_uss(b"Private_Clean: 1 kB\nPrivate_Dirty: 2 kB\nPrivate_Hugetlb: 8 kB\n"),
            Some(11 * 1024)
        );
        assert_eq!(parse_uss(b"Private_Dirty: 2 kB\n"), None);
        assert_eq!(
            parse_uss(b"Private_Clean: 0 kB\nPrivate_Dirty: 0 kB\n"),
            Some(0)
        );
    }

    struct Fixture {
        path: PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            static IDX: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "ahao-monitor-linux-{}-{}",
                std::process::id(),
                IDX.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            let fixture = Self { path };
            let pid = std::process::id();
            fixture.put("self/stat", &sample(pid, "fixture", "R", 80));
            fixture.put("self/status", &format!("NStgid:\t{pid}\n"));
            fixture
        }
        fn put(&self, path: &str, data: &str) {
            let dest = self.path.join(path);
            fs::create_dir_all(dest.parent().unwrap()).unwrap();
            fs::write(&dest, data).unwrap();
        }
        fn platform(&self) -> Platform {
            let root = ProcRoot::open(&self.path).unwrap();
            let pid_namespace = proc_namespace(&root, std::process::id());
            Platform {
                root: Some(root),
                pid_namespace,
                hz: Some(100),
                page_size: Some(4096),
                boot_100ns: Some(FILETIME_1970),
            }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
    fn future() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    #[test]
    fn fixture_preserves_units_and_identity_and_reports_missing_data() {
        let f = Fixture::new();
        f.put("stat", "cpu 100 10 20 50 7 3 2 8 60 5\ncpu0 1 2 3 4\n");
        f.put("meminfo", "MemTotal: 1024 kB\nMemAvailable: 400 kB\n");
        f.put("18/stat", &sample(18, "worker", "R", 909));
        f.put("18/task/18/stat", &sample(18, "worker", "R", 909));
        f.put("18/task/19/stat", &sample(19, "helper )", "S", 910));
        let mut p = f.platform();
        assert_eq!(p.host_cpu().unwrap(), (57, 200));
        assert_eq!(p.host_mem().unwrap(), (1024 * 1024, 400 * 1024));
        let snap = p.snapshot(future()).unwrap();
        assert_eq!(snap.processes.len(), 1);
        let row = p.process(18).unwrap();
        assert_eq!(row.identity, 909);
        assert_eq!(row.created_100ns, Some(FILETIME_1970 + 90_900_000));
        let mem = p.memory(18, row.identity, future());
        assert_eq!(mem.rss_bytes, Some(3 * 4096));
        assert_eq!(mem.uss_bytes, None);
        assert_eq!(mem.private_commit_bytes, None);
        assert!(mem.issues.iter().any(|x| x == "uss:not_found"));
        f.put(
            "18/smaps_rollup",
            "Rss: 80 kB\nPrivate_Clean: 4 kB\nPrivate_Dirty: 16 kB\n",
        );
        let mem = p.memory(18, row.identity, future());
        assert_eq!(mem.rss_bytes, Some(80 * 1024));
        assert_eq!(mem.uss_bytes, Some(20 * 1024));
        let t = p.threads(18, 909, 5, future()).unwrap();
        assert_eq!(t.threads.len(), 2);
        assert_eq!(t.threads[1].name.as_deref(), Some("helper )"));
        assert_eq!(t.threads[1].identity, Some(910));
        assert!(p
            .threads(18, 909, 1, future())
            .unwrap()
            .issues
            .iter()
            .any(|v| v == "threads:limit"));
        f.put("18/stat", &sample(18, "replacement", "R", 911));
        assert_eq!(p.memory(18, 909, future()).rss_bytes, None);
        assert!(p.threads(18, 909, 1, future()).is_err());
        f.put("meminfo", "MemTotal: 100 kB\n");
        assert!(p.host_mem().is_err());
        assert!(!p.snapshot(Instant::now()).unwrap().issues.is_empty());
    }

    #[test]
    fn namespace_mismatch_and_unverified_status_refuse_pid_metrics_only() {
        let f = Fixture::new();
        f.put("stat", "cpu 100 10 20 50 7 3 2 8 60 5\n");
        f.put("meminfo", "MemTotal: 1024 kB\nMemAvailable: 400 kB\n");
        f.put("18/stat", &sample(18, "not-local", "R", 909));
        f.put("18/task/18/stat", &sample(18, "not-local", "R", 909));
        let own_pid = std::process::id();
        let other_pid = if own_pid == 1 { 2 } else { 1 };

        f.put("self/stat", &sample(other_pid, "fixture", "R", 80));
        let mut p = f.platform();
        assert_eq!(p.process(18).err().as_deref(), Some(NAMESPACE_MISMATCH));
        assert_eq!(
            p.snapshot(future()).err().as_deref(),
            Some(NAMESPACE_MISMATCH)
        );
        assert_eq!(
            p.threads(18, 909, 10, future()).err().as_deref(),
            Some(NAMESPACE_MISMATCH)
        );
        let mem = p.memory(18, 909, future());
        assert!(
            mem.rss_bytes.is_none()
                && mem.uss_bytes.is_none()
                && mem.private_commit_bytes.is_none()
        );
        assert_eq!(mem.issues, vec![NAMESPACE_MISMATCH]);
        assert_eq!(p.host_cpu().unwrap(), (57, 200));
        assert_eq!(p.host_mem().unwrap(), (1024 * 1024, 400 * 1024));

        // Matching numbers alone aren't a sufficient namespace proof.
        f.put("self/stat", &sample(own_pid, "fixture", "R", 80));
        f.put("self/status", &format!("NStgid:\t{own_pid}\t{own_pid}\n"));
        assert_eq!(
            f.platform().process(18).err().as_deref(),
            Some(NAMESPACE_MISMATCH)
        );

        f.put("self/status", "Name:\tfixture\n");
        assert_eq!(
            f.platform().process(18).err().as_deref(),
            Some(NAMESPACE_UNVERIFIED)
        );
        f.put("self/status", "NStgid:\tbad\n");
        assert_eq!(
            f.platform().process(18).err().as_deref(),
            Some(NAMESPACE_UNVERIFIED)
        );

        f.put("self/status", &format!("NStgid:\t{own_pid}\n"));
        assert_eq!(f.platform().process(18).unwrap().identity, 909);
    }

    #[test]
    fn proc_root_keeps_using_original_directory_after_path_replacement() {
        let f = Fixture::new();
        f.put("original/18/stat", &sample(18, "original", "R", 123));
        let r = ProcRoot::open(&f.path.join("original")).unwrap();
        fs::rename(f.path.join("original"), f.path.join("renamed")).unwrap();
        f.put("original/18/stat", &sample(18, "replacement", "R", 456));
        assert_eq!(
            stat(&r.bounded("18/stat", 8192).unwrap(), 18)
                .unwrap()
                .start,
            123
        );
        let pids = r
            .entries(".")
            .unwrap()
            .filter_map(|item| item.unwrap())
            .collect::<Vec<_>>();
        assert_eq!(pids, vec![18]);
    }

    #[test]
    fn real_procfs_collects_the_test_process_and_threads() {
        let mut p = Platform::new();
        assert!(p.cores() > 0);
        let (idle, total) = p.host_cpu().unwrap();
        assert!(total > 0 && idle <= total);
        let (total, available) = p.host_mem().unwrap();
        assert!(total > 0 && available <= total);
        let pid = std::process::id();
        let row = p.process(pid).unwrap();
        assert_eq!(row.pid, pid);
        assert!(row.created_100ns.is_some_and(|t| t > FILETIME_1970));
        assert!(row.cpu_time_100ns.is_some());
        let mem = p.memory(pid, row.identity, future());
        assert!(mem.rss_bytes.is_some());
        assert!(mem.private_commit_bytes.is_none());
        let tids = p.threads(pid, row.identity, 4096, future()).unwrap();
        assert!(tids.threads.iter().any(|t| t.tid == u64::from(pid)));
    }
}
