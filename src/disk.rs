//! Asynchronous, bounded, read-only directory sizing. Counts logical file lengths
//! per directory entry, not unique physical allocation. No file contents are read.
use serde_json::{json, Value};
#[cfg(windows)]
use std::{
    collections::BTreeSet,
    ffi::c_void,
    io,
    sync::atomic::AtomicUsize,
    time::Instant,
};
#[cfg(any(windows, test))]
use std::{
    fs,
    path::{Component, Path, PathBuf},
};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "disk_unix.rs"]
mod unix;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use unix::{checked, measure as platform_measure};

const ENTRY_BUDGET: usize = 1_000_000;
const TIME_BUDGET: Duration = Duration::from_secs(30);
/// Bound the number of ancestor handles held for a configured absolute path.
const CONFIG_ROOT_COMPONENT_BUDGET: usize = 64;
/// Bound the traversal stack independently; the selected directory is level one.
const SCAN_LEVEL_BUDGET: usize = 64;
#[cfg(windows)]
const PARALLEL_WORKERS: usize = 4;
const INVALID_PATH: &str =
    "invalid directory name or path; supply an absolute local project directory";

#[derive(Debug, Clone, Copy)]
enum PathCheckError {
    Unavailable,
    TooDeep,
}

#[derive(Debug, Clone)]
pub struct DirTarget {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone)]
pub(crate) struct DiskMeasurement {
    pub status: &'static str,
    pub scanned_at_ms: u64,
    pub bytes: Option<u64>,
    pub files: Option<u64>,
    pub partial: bool,
    pub volume_total_bytes: Option<u64>,
    pub volume_available_bytes: Option<u64>,
    pub issues: Vec<String>,
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(windows)]
fn refused() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "unsafe or unavailable directory",
    )
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    };
    use std::path::Prefix;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetDriveTypeW(root: *const u16) -> u32;
        fn GetDiskFreeSpaceExW(
            path: *const u16,
            available: *mut u64,
            total: *mut u64,
            free: *mut u64,
        ) -> i32;
        fn GetCurrentThread() -> *mut c_void;
        fn SetThreadPriority(thread: *mut c_void, priority: i32) -> i32;
    }
    pub fn set_low_priority() {
        // THREAD_PRIORITY_BELOW_NORMAL (-1) keeps background scans from
        // competing with host workloads or real-time CPU sampling.
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), -1);
        }
    }
    pub fn is_link(m: &fs::Metadata) -> bool {
        m.file_attributes() & 0x400 != 0
    }

    pub fn local(path: &Path) -> bool {
        let Some(Component::Prefix(p)) = path.components().next() else {
            return false;
        };
        let Prefix::Disk(letter) = p.kind() else {
            return false;
        };
        let root = [letter as u16, 58, 92, 0];
        // 2 removable, 3 fixed, 5 optical, 6 RAM. Fail closed for mapped remote drives.
        matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3 | 5 | 6)
    }
    pub fn safe_part(s: &str) -> bool {
        if s.ends_with([' ', '.']) || s.contains([':', '*', '?', '"', '<', '>', '|']) {
            return false;
        }
        let stem = s
            .split('.')
            .next()
            .unwrap_or("")
            .trim_end_matches(' ')
            .to_ascii_uppercase();
        if matches!(
            stem.as_str(),
            "CON" | "NUL" | "AUX" | "PRN" | "CONIN$" | "CONOUT$"
        ) {
            return false;
        }
        let serial = stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"));
        !matches!(
            serial,
            Some("0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
        )
    }
    pub fn guard(path: &Path) -> io::Result<fs::File> {
        // Open the reparse object itself for attributes, not its target. Retain the
        // handle while walking below it; do not allow rename/delete or new writers
        // on the directory itself. Opening/creating files inside is unaffected.
        let f = fs::OpenOptions::new()
            .access_mode(0x80)
            .share_mode(1)
            .custom_flags(0x0200_0000 | 0x0020_0000)
            .open(path)?;
        let m = f.metadata()?;
        if !m.is_dir() || is_link(&m) {
            return Err(refused());
        }
        Ok(f)
    }
    pub fn volume(path: &Path) -> Option<(u64, u64)> {
        // Only checked()'s normalized, validated DOS-drive path reaches this
        // function. The held ancestor guards exclude junctions/mount points.
        // Add the long-path prefix internally for Win32; never accept it from
        // configuration or use it to resolve an unchecked path.
        let p: Vec<u16> = r"\\?\"
            .encode_utf16()
            .chain(path.as_os_str().encode_wide())
            .chain([0])
            .collect();
        let (mut available, mut total) = (0u64, 0u64);
        let ok = unsafe {
            GetDiskFreeSpaceExW(p.as_ptr(), &mut available, &mut total, std::ptr::null_mut())
        };
        (ok != 0).then_some((total, available))
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod platform {
    pub fn set_low_priority() {}
}

#[cfg(windows)]
fn checked(path: &str) -> Result<(PathBuf, Vec<fs::File>), PathCheckError> {
    let p = Path::new(path);
    if path.chars().any(char::is_control)
        || !p.is_absolute()
        || path.starts_with("//")
        || path.starts_with(r"\\")
        || path.split(['/', '\\']).any(|s| s == "." || s == "..")
    {
        return Err(PathCheckError::Unavailable);
    }
    let mut normalized = PathBuf::new();
    let mut count = 0;
    for c in p.components() {
        match c {
            Component::Prefix(_) | Component::RootDir => {}
            Component::Normal(part) if part.to_str().is_some_and(platform::safe_part) => {
                count += 1;
            }
            _ => return Err(PathCheckError::Unavailable),
        }
        normalized.push(c.as_os_str());
    }
    if count > CONFIG_ROOT_COMPONENT_BUDGET {
        return Err(PathCheckError::TooDeep);
    }
    if count == 0 || !platform::local(&normalized) {
        return Err(PathCheckError::Unavailable);
    }
    let chain: Vec<_> = normalized.ancestors().collect();
    let guards = chain
        .into_iter()
        .rev()
        .map(platform::guard)
        .collect::<io::Result<Vec<_>>>()
        .map_err(|_| PathCheckError::Unavailable)?;
    Ok((normalized, guards))
}

/// Existing absolute local directories only, never a drive root. Report an
/// explicit configured-path depth error without exposing system error details.
pub fn validate_path(path: &str) -> Result<(), &'static str> {
    checked(path).map(|_| ()).map_err(|e| match e {
        PathCheckError::Unavailable => INVALID_PATH,
        PathCheckError::TooDeep => "configured directory exceeds 64 path components",
    })
}

#[cfg(windows)]
struct Frame {
    _guard: Option<fs::File>,
    entries: fs::ReadDir,
}

#[cfg(windows)]
struct SubtreeTotals {
    bytes: u64,
    files: u64,
    issues: BTreeSet<&'static str>,
    partial: bool,
    cancelled: bool,
}

#[cfg(windows)]
fn claim_entry(examined: &AtomicUsize, limit: usize) -> bool {
    let mut cur = examined.load(Ordering::Relaxed);
    loop {
        if cur >= limit {
            return false;
        }
        match examined.compare_exchange_weak(
            cur,
            cur + 1,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return true,
            Err(next) => cur = next,
        }
    }
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn walk_subtree(
    sub: PathBuf,
    start: Instant,
    timeout: Duration,
    limit: usize,
    examined: &AtomicUsize,
    stop_scan: &AtomicBool,
    cancel: &AtomicBool,
    totals: &mut SubtreeTotals,
) {
    if cancel.load(Ordering::Relaxed) {
        totals.cancelled = true;
        return;
    }
    if stop_scan.load(Ordering::Relaxed) {
        return;
    }
    // Recheck the opened object rather than trusting earlier enumeration.
    let (guard, entries) = match platform::guard(&sub).and_then(|g| fs::read_dir(&sub).map(|r| (g, r)))
    {
        Ok(pair) => pair,
        Err(_) => {
            totals.issues.insert("directory_unreadable");
            totals.partial = true;
            return;
        }
    };
    let mut stack = vec![Frame {
        _guard: Some(guard),
        entries,
    }];
    while !stack.is_empty() {
        if cancel.load(Ordering::Relaxed) {
            totals.cancelled = true;
            return;
        }
        if stop_scan.load(Ordering::Relaxed) {
            return;
        }
        if start.elapsed() >= timeout {
            totals.issues.insert("time_limit");
            totals.partial = true;
            stop_scan.store(true, Ordering::Relaxed);
            return;
        }
        let Some(next) = stack.last_mut().unwrap().entries.next() else {
            stack.pop();
            continue;
        };
        if !claim_entry(examined, limit) {
            totals.issues.insert("entry_limit");
            totals.partial = true;
            stop_scan.store(true, Ordering::Relaxed);
            return;
        }
        let Ok(entry) = next else {
            totals.issues.insert("entry_unreadable");
            totals.partial = true;
            continue;
        };
        let Ok(meta) = entry.metadata() else {
            totals.issues.insert("entry_unreadable");
            totals.partial = true;
            continue;
        };
        // DirEntry::metadata never follows a symbolic link. Exclude *all* reparse
        // points, including junctions, cloud placeholders and directory mount points.
        if platform::is_link(&meta) {
            continue;
        }
        if meta.is_file() {
            if let Some(sum) = totals.bytes.checked_add(meta.len()) {
                totals.bytes = sum;
                totals.files += 1;
            } else {
                totals.issues.insert("size_overflow");
                totals.partial = true;
                stop_scan.store(true, Ordering::Relaxed);
                return;
            }
        } else if meta.is_dir() {
            // Root is level 1; stack[0] is level 2, so current level is stack.len() + 1.
            if stack.len() + 1 >= SCAN_LEVEL_BUDGET {
                totals.issues.insert("depth_limit");
                totals.partial = true;
                continue;
            }
            if !entry.file_name().to_str().is_some_and(platform::safe_part) {
                totals.issues.insert("unsafe_name");
                totals.partial = true;
                continue;
            }
            let child = entry.path();
            match platform::guard(&child).and_then(|g| fs::read_dir(&child).map(|r| (g, r))) {
                Ok((child_guard, child_entries)) => stack.push(Frame {
                    _guard: Some(child_guard),
                    entries: child_entries,
                }),
                Err(_) => {
                    totals.issues.insert("directory_unreadable");
                    totals.partial = true;
                }
            }
        }
    }
}

#[cfg(windows)]
fn platform_measure(
    path: &str,
    limit: usize,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Option<DiskMeasurement> {
    let start = Instant::now();
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let Ok((root, _ancestors)) = checked(path) else {
        return Some(DiskMeasurement {
            status: "error",
            scanned_at_ms: now_ms(),
            bytes: None,
            files: None,
            partial: false,
            volume_total_bytes: None,
            volume_available_bytes: None,
            issues: vec!["directory_unavailable".to_string()],
        });
    };
    let mut issues = BTreeSet::new();
    let (volume_total_bytes, volume_available_bytes) = match platform::volume(&root) {
        Some((total, avail)) => (Some(total), Some(avail)),
        None => {
            issues.insert("volume_unavailable");
            (None, None)
        }
    };
    let Ok(mut root_entries) = fs::read_dir(&root) else {
        issues.insert("directory_unreadable");
        return Some(DiskMeasurement {
            status: "error",
            scanned_at_ms: now_ms(),
            bytes: None,
            files: None,
            partial: false,
            volume_total_bytes,
            volume_available_bytes,
            issues: issues.into_iter().map(str::to_string).collect(),
        });
    };

    let examined = AtomicUsize::new(0);
    let stop_scan = AtomicBool::new(false);
    let (mut bytes, mut files) = (0u64, 0u64);
    let mut partial = false;
    let mut subdirs = Vec::new();

    loop {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        if start.elapsed() >= timeout {
            issues.insert("time_limit");
            partial = true;
            stop_scan.store(true, Ordering::Relaxed);
            break;
        }
        let Some(next) = root_entries.next() else {
            break;
        };
        if !claim_entry(&examined, limit) {
            issues.insert("entry_limit");
            partial = true;
            stop_scan.store(true, Ordering::Relaxed);
            break;
        }
        let Ok(entry) = next else {
            issues.insert("entry_unreadable");
            partial = true;
            continue;
        };
        let Ok(meta) = entry.metadata() else {
            issues.insert("entry_unreadable");
            partial = true;
            continue;
        };
        if platform::is_link(&meta) {
            continue;
        }
        if meta.is_file() {
            if let Some(sum) = bytes.checked_add(meta.len()) {
                bytes = sum;
                files += 1;
            } else {
                issues.insert("size_overflow");
                partial = true;
                stop_scan.store(true, Ordering::Relaxed);
                break;
            }
        } else if meta.is_dir() {
            if 1 >= SCAN_LEVEL_BUDGET {
                issues.insert("depth_limit");
                partial = true;
                continue;
            }
            if !entry.file_name().to_str().is_some_and(platform::safe_part) {
                issues.insert("unsafe_name");
                partial = true;
                continue;
            }
            subdirs.push(entry.path());
        }
    }
    drop(root_entries);

    if cancel.load(Ordering::Relaxed) {
        return None;
    }

    if !subdirs.is_empty() && !stop_scan.load(Ordering::Relaxed) {
        let workers = if subdirs.len() >= 4 && limit > 256 && !timeout.is_zero() {
            subdirs.len().min(PARALLEL_WORKERS)
        } else {
            1
        };

        if workers == 1 {
            let mut totals = SubtreeTotals {
                bytes: 0,
                files: 0,
                issues: BTreeSet::new(),
                partial: false,
                cancelled: false,
            };
            for sub in subdirs {
                walk_subtree(
                    sub,
                    start,
                    timeout,
                    limit,
                    &examined,
                    &stop_scan,
                    cancel,
                    &mut totals,
                );
                if totals.cancelled || stop_scan.load(Ordering::Relaxed) {
                    break;
                }
            }
            if totals.cancelled || cancel.load(Ordering::Relaxed) {
                return None;
            }
            if let Some(sum) = bytes.checked_add(totals.bytes) {
                bytes = sum;
                files += totals.files;
            } else {
                issues.insert("size_overflow");
                partial = true;
            }
            issues.extend(totals.issues);
            partial |= totals.partial;
        } else {
            let queue = Mutex::new(subdirs);
            let worker_results: Vec<SubtreeTotals> = thread::scope(|scope| {
                let handles: Vec<_> = (0..workers)
                    .map(|_| {
                        scope.spawn(|| {
                            platform::set_low_priority();
                            let mut totals = SubtreeTotals {
                                bytes: 0,
                                files: 0,
                                issues: BTreeSet::new(),
                                partial: false,
                                cancelled: false,
                            };
                            loop {
                                if cancel.load(Ordering::Relaxed) {
                                    totals.cancelled = true;
                                    break;
                                }
                                if stop_scan.load(Ordering::Relaxed) {
                                    break;
                                }
                                let next_sub = {
                                    let mut guard = queue.lock().unwrap();
                                    guard.pop()
                                };
                                let Some(sub) = next_sub else {
                                    break;
                                };
                                walk_subtree(
                                    sub,
                                    start,
                                    timeout,
                                    limit,
                                    &examined,
                                    &stop_scan,
                                    cancel,
                                    &mut totals,
                                );
                                if totals.cancelled {
                                    break;
                                }
                            }
                            totals
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap())
                    .collect()
            });

            if cancel.load(Ordering::Relaxed) || worker_results.iter().any(|r| r.cancelled) {
                return None;
            }
            for r in worker_results {
                if let Some(sum) = bytes.checked_add(r.bytes) {
                    bytes = sum;
                    files += r.files;
                } else {
                    issues.insert("size_overflow");
                    partial = true;
                }
                issues.extend(r.issues);
                partial |= r.partial;
            }
        }
    }

    if cancel.load(Ordering::Relaxed) {
        return None;
    }

    Some(DiskMeasurement {
        status: if partial { "partial" } else { "ready" },
        scanned_at_ms: now_ms(),
        bytes: Some(bytes),
        files: Some(files),
        partial,
        volume_total_bytes,
        volume_available_bytes,
        issues: issues.into_iter().map(str::to_string).collect(),
    })
}

#[derive(Debug, Clone)]
struct DirEntryState {
    name: String,
    path: String,
    generation: u64,
    status: &'static str,
    scanning: bool,
    queued: bool,
    rescan_requested: bool,
    scanned_at_ms: Option<u64>,
    bytes: Option<u64>,
    files: Option<u64>,
    partial: bool,
    volume_total_bytes: Option<u64>,
    volume_available_bytes: Option<u64>,
    issues: Vec<String>,
}

impl DirEntryState {
    fn new_scanning(name: String, path: String, generation: u64) -> Self {
        Self {
            name,
            path,
            generation,
            status: "scanning",
            scanning: true,
            queued: true,
            rescan_requested: false,
            scanned_at_ms: None,
            bytes: None,
            files: None,
            partial: false,
            volume_total_bytes: None,
            volume_available_bytes: None,
            issues: Vec::new(),
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "path": self.path,
            "status": self.status,
            "scanning": self.scanning,
            "scanned_at_ms": self.scanned_at_ms,
            "bytes": self.bytes,
            "files": self.files,
            "partial": self.partial,
            "volume_total_bytes": self.volume_total_bytes,
            "volume_available_bytes": self.volume_available_bytes,
            "issues": self.issues,
        })
    }
}

struct WorkerShared {
    entries: Vec<DirEntryState>,
    queue: VecDeque<(String, u64)>,
    stop: bool,
    active_key: Option<(String, u64)>,
    active_cancel: Option<Arc<AtomicBool>>,
}

/// Dedicated low-priority background disk scanner.
/// Reads (`snapshot`) and enqueue operations (`configure`, `scan`) never block on filesystem traversal.
pub struct DiskWorker {
    shared: Arc<(Mutex<WorkerShared>, Condvar)>,
    handle: Option<thread::JoinHandle<()>>,
    next_gen: u64,
}

impl DiskWorker {
    pub fn new() -> Self {
        Self {
            shared: Arc::new((
                Mutex::new(WorkerShared {
                    entries: Vec::new(),
                    queue: VecDeque::new(),
                    stop: false,
                    active_key: None,
                    active_cancel: None,
                }),
                Condvar::new(),
            )),
            handle: None,
            next_gen: 1,
        }
    }

    fn ensure_thread(&mut self) {
        if self.handle.is_some() {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let handle = thread::Builder::new()
            .name("disk-scanner".to_string())
            .spawn(move || {
                platform::set_low_priority();
                worker_loop(shared);
            })
            .expect("spawn disk-scanner thread");
        self.handle = Some(handle);
    }

    /// Reconciles configured directories. Unchanged `(name, path)` entries keep
    /// their cached snapshots without interrupting active scans; new or changed
    /// entries are queued immediately for background measurement.
    pub fn configure(&mut self, dirs: &[DirTarget]) {
        let need_thread = {
            let (lock, cvar) = &*self.shared;
            let mut state = lock.lock().unwrap();
            let prev = std::mem::take(&mut state.entries);
            let mut next_entries = Vec::with_capacity(dirs.len());

            for target in dirs {
                if let Some(existing) = prev
                    .iter()
                    .find(|e| e.name == target.name && e.path == target.path)
                {
                    next_entries.push(existing.clone());
                } else {
                    let gen = self.next_gen;
                    self.next_gen = self.next_gen.wrapping_add(1).max(1);
                    next_entries.push(DirEntryState::new_scanning(
                        target.name.clone(),
                        target.path.clone(),
                        gen,
                    ));
                    state.queue.push_back((target.name.clone(), gen));
                }
            }

            state.entries = next_entries;
            {
                let WorkerShared { entries, queue, .. } = &mut *state;
                queue.retain(|(name, gen)| {
                    entries
                        .iter()
                        .any(|e| e.name == *name && e.generation == *gen)
                });
            }

            if let Some((active_name, active_gen)) = &state.active_key {
                let still_active = state
                    .entries
                    .iter()
                    .any(|e| e.name == *active_name && e.generation == *active_gen);
                if !still_active {
                    if let Some(cancel) = &state.active_cancel {
                        cancel.store(true, Ordering::Relaxed);
                    }
                }
            }

            let need_thread = !state.queue.is_empty();
            cvar.notify_one();
            need_thread
        };
        if need_thread {
            self.ensure_thread();
        }
    }

    /// Queues a fresh background scan for all configured directories (or only
    /// those matching `names`). Preserves existing snapshots while rescanning.
    pub fn scan(&mut self, names: Option<&[String]>) -> (usize, Vec<Value>) {
        let (queued, snapshot, need_thread) = {
            let (lock, cvar) = &*self.shared;
            let mut state = lock.lock().unwrap();
            let active_key = state.active_key.clone();
            let mut queued = 0usize;
            let mut to_push = Vec::new();

            for entry in &mut state.entries {
                if let Some(filter) = names {
                    if !filter.iter().any(|n| n == &entry.name) {
                        continue;
                    }
                }
                queued += 1;
                if entry.queued {
                    entry.scanning = true;
                } else if active_key
                    .as_ref()
                    .is_some_and(|(n, g)| *n == entry.name && *g == entry.generation)
                {
                    entry.rescan_requested = true;
                    entry.scanning = true;
                } else {
                    entry.queued = true;
                    entry.scanning = true;
                    to_push.push((entry.name.clone(), entry.generation));
                }
            }
            for item in to_push {
                state.queue.push_back(item);
            }
            let snapshot = state.entries.iter().map(DirEntryState::to_json).collect();
            let need_thread = !state.queue.is_empty();
            cvar.notify_one();
            (queued, snapshot, need_thread)
        };
        if need_thread {
            self.ensure_thread();
        }
        (queued, snapshot)
    }

    /// Non-blocking O(1) snapshot of current directory metrics.
    pub fn snapshot(&self) -> Vec<Value> {
        let (lock, _) = &*self.shared;
        let state = lock.lock().unwrap();
        state.entries.iter().map(DirEntryState::to_json).collect()
    }

    /// Cancels any active scan and joins the background scanner thread cleanly.
    pub fn shutdown(&mut self) {
        {
            let (lock, cvar) = &*self.shared;
            let mut state = lock.lock().unwrap();
            state.stop = true;
            state.queue.clear();
            if let Some(cancel) = &state.active_cancel {
                cancel.store(true, Ordering::Relaxed);
            }
            cvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for DiskWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn worker_loop(shared: Arc<(Mutex<WorkerShared>, Condvar)>) {
    let (lock, cvar) = &*shared;
    loop {
        let (name, path, gen, cancel) = {
            let mut state = lock.lock().unwrap();
            while !state.stop && state.queue.is_empty() {
                state = cvar.wait(state).unwrap();
            }
            if state.stop {
                return;
            }
            let Some((name, gen)) = state.queue.pop_front() else {
                continue;
            };
            let Some(entry) = state
                .entries
                .iter_mut()
                .find(|e| e.name == name && e.generation == gen)
            else {
                continue;
            };
            entry.queued = false;
            entry.scanning = true;
            let path = entry.path.clone();
            let cancel = Arc::new(AtomicBool::new(false));
            state.active_key = Some((name.clone(), gen));
            state.active_cancel = Some(Arc::clone(&cancel));
            (name, path, gen, cancel)
        };

        let result = platform_measure(&path, ENTRY_BUDGET, TIME_BUDGET, &cancel);

        {
            let mut state = lock.lock().unwrap();
            state.active_key = None;
            state.active_cancel = None;
            if state.stop {
                return;
            }
            if cancel.load(Ordering::Relaxed) {
                continue;
            }
            let Some(measured) = result else {
                continue;
            };
            let mut requeue = false;
            if let Some(entry) = state
                .entries
                .iter_mut()
                .find(|e| e.name == name && e.generation == gen)
            {
                entry.status = measured.status;
                entry.scanned_at_ms = Some(measured.scanned_at_ms);
                entry.bytes = measured.bytes;
                entry.files = measured.files;
                entry.partial = measured.partial;
                entry.volume_total_bytes = measured.volume_total_bytes;
                entry.volume_available_bytes = measured.volume_available_bytes;
                entry.issues = measured.issues;
                if entry.rescan_requested {
                    entry.rescan_requested = false;
                    entry.queued = true;
                    entry.scanning = true;
                    requeue = true;
                } else {
                    entry.scanning = false;
                }
            }
            if requeue {
                state.queue.push_back((name, gen));
            }
        }
    }
}

#[cfg(test)]
fn measure(name: &str, path: &str, limit: usize, timeout: Duration) -> Value {
    let cancel = AtomicBool::new(false);
    let m = platform_measure(path, limit, timeout, &cancel).unwrap();
    json!({
        "name": name,
        "path": path,
        "status": m.status,
        "scanning": false,
        "scanned_at_ms": m.scanned_at_ms,
        "bytes": m.bytes,
        "files": m.files,
        "partial": m.partial,
        "volume_total_bytes": m.volume_total_bytes,
        "volume_available_bytes": m.volume_available_bytes,
        "issues": m.issues,
    })
}

#[cfg(test)]
fn collect(name: &str, path: &str) -> Value {
    measure(name, path, ENTRY_BUDGET, TIME_BUDGET)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    static ID: AtomicU64 = AtomicU64::new(0);
    pub(super) fn fixture() -> PathBuf {
        let tmp = std::env::temp_dir();
        // macOS commonly returns /var/... which is a symlink. Only resolve
        // the test fixture base, not any provided/configured user directory.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let tmp = fs::canonicalize(tmp).unwrap();
        let p = tmp.join(format!(
            "ahao-sidecar-disk-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&p).unwrap();
        p
    }
    /// Tracks only synthetic paths this test successfully creates, removing
    /// them in reverse order even if an assertion fails.
    struct TreeFixture {
        dirs: Vec<PathBuf>,
        files: Vec<PathBuf>,
    }
    impl TreeFixture {
        fn new() -> Self {
            Self {
                dirs: vec![fixture()],
                files: Vec::new(),
            }
        }
        fn deepest(&self) -> &Path {
            self.dirs.last().unwrap()
        }
        fn push_dir(&mut self, part: &str) {
            let next = self.deepest().join(part);
            fs::create_dir(&next).unwrap();
            self.dirs.push(next);
        }
        fn write(&mut self, name: &str, data: &[u8]) {
            let path = self.deepest().join(name);
            fs::write(&path, data).unwrap();
            self.files.push(path);
        }
    }
    impl Drop for TreeFixture {
        fn drop(&mut self) {
            for file in self.files.iter().rev() {
                let _ = fs::remove_file(file);
            }
            for dir in self.dirs.iter().rev() {
                let _ = fs::remove_dir(dir);
            }
        }
    }
    #[cfg(windows)]
    #[test]
    fn long_valid_root_retains_volume_metrics() {
        use std::os::windows::ffi::OsStrExt;

        let mut tree = TreeFixture::new();
        let short = measure(
            "test",
            tree.deepest().to_str().unwrap(),
            100,
            Duration::from_secs(10),
        );
        while tree.deepest().as_os_str().encode_wide().count() <= 300 {
            tree.push_dir("ordinary-directory-for-long-path-volume-regression");
        }
        tree.write("entry", b"123");
        let path = tree.deepest().to_str().unwrap();
        assert!(validate_path(path).is_ok());
        // Only an ordinary configured path is allowed; the Win32 prefix is
        // introduced internally after validation.
        assert!(validate_path(&format!(r"\\?\{path}")).is_err());
        let long = measure("test", path, 100, Duration::from_secs(10));
        assert_eq!(long["status"], "ready");
        assert_eq!(long["bytes"], 3);
        assert_eq!(long["files"], 1);
        assert_eq!(long["partial"], false);
        assert!(short["volume_total_bytes"].as_u64().unwrap() > 0);
        assert_eq!(long["volume_total_bytes"], short["volume_total_bytes"]);
        assert!(long["volume_available_bytes"].as_u64().is_some());
        assert!(!long["issues"]
            .as_array()
            .unwrap()
            .contains(&json!("volume_unavailable")));
    }
    #[test]
    fn configured_path_depth_is_independent_of_scan_depth() {
        let mut tree = TreeFixture::new();
        let initial_components = tree
            .deepest()
            .components()
            .filter(|c| matches!(c, Component::Normal(_)))
            .count();
        assert!(initial_components < CONFIG_ROOT_COMPONENT_BUDGET);
        for _ in initial_components..CONFIG_ROOT_COMPONENT_BUDGET {
            tree.push_dir("d");
        }
        let max_root = tree.deepest().to_path_buf();
        assert!(validate_path(max_root.to_str().unwrap()).is_ok());
        tree.push_dir("d");
        let too_deep = tree.deepest().to_str().unwrap();
        assert_eq!(
            validate_path(too_deep),
            Err("configured directory exceeds 64 path components")
        );
        // A valid root at the configuration limit must still be able to scan
        // descendants beyond that absolute path depth.
        tree.write("entry", b"123");
        let result = measure(
            "test",
            max_root.to_str().unwrap(),
            100,
            Duration::from_secs(10),
        );
        assert_eq!(result["status"], "ready");
        assert_eq!(result["bytes"], 3);
        assert_eq!(result["files"], 1);
        assert_eq!(result["partial"], false);
    }
    #[test]
    fn scan_depth_budget_counts_root_as_first_level() {
        let mut tree = TreeFixture::new();
        let root = tree.deepest().to_path_buf();
        for _ in 1..SCAN_LEVEL_BUDGET {
            tree.push_dir("d");
        }
        tree.write("last-counted", b"123");
        tree.push_dir("d");
        tree.write("not-counted", b"12345");

        let result = measure("test", root.to_str().unwrap(), 200, Duration::from_secs(10));
        assert_eq!(result["status"], "partial");
        assert_eq!(result["bytes"], 3);
        assert_eq!(result["files"], 1);
        assert_eq!(result["partial"], true);
        assert!(result["issues"]
            .as_array()
            .unwrap()
            .contains(&json!("depth_limit")));
    }
    #[test]
    fn rejects_unsafe_paths_before_walking() {
        for p in [
            "",
            ".",
            "..",
            "relative",
            r"C:foo",
            r"\\host\share\foo",
            r"\\?\C:\foo",
            "//host/share/a",
            r"C:\x\..\y",
            "a\0b",
        ] {
            assert!(validate_path(p).is_err(), "{p:?}");
        }
    }
    #[test]
    fn real_sizes_empty_unavailable_budget() {
        let p = fixture();
        let s = p.to_str().unwrap();
        assert!(validate_path(s).is_ok());
        let empty = collect("test", s);
        assert_eq!(empty["status"], "ready");
        assert_eq!(empty["bytes"], 0);
        assert_eq!(empty["files"], 0);
        assert_eq!(empty["partial"], false);
        fs::create_dir(p.join("sub")).unwrap();
        fs::write(p.join("one"), b"123").unwrap();
        fs::write(p.join("sub").join("two"), b"12345").unwrap();
        let o = collect("test", s);
        assert_eq!(o["status"], "ready");
        assert_eq!(o["bytes"], 8);
        assert_eq!(o["files"], 2);
        assert_eq!(o["partial"], false);
        assert!(
            o["volume_total_bytes"].as_u64().unwrap() > 0
                && o["volume_available_bytes"].as_u64().is_some()
        );
        let b = measure("test", s, 1, Duration::from_secs(2));
        assert_eq!(b["status"], "partial");
        assert_eq!(b["partial"], true);
        assert!(b["issues"]
            .as_array()
            .unwrap()
            .contains(&json!("entry_limit")));
        let t = measure("test", s, 100, Duration::ZERO);
        assert_eq!(t["status"], "partial");
        assert_eq!(t["partial"], true);
        assert!(t["issues"]
            .as_array()
            .unwrap()
            .contains(&json!("time_limit")));
        let missing = collect("test", p.join("missing").to_str().unwrap());
        assert_eq!(missing["status"], "error");
        assert!(missing["bytes"].is_null());
        assert!(missing["files"].is_null());
        assert_eq!(missing["partial"], false);
        assert!(missing["issues"]
            .as_array()
            .unwrap()
            .contains(&json!("directory_unavailable")));
        // Only remove the exact synthetic files and directories created by this test.
        fs::remove_file(p.join("one")).unwrap();
        fs::remove_file(p.join("sub/two")).unwrap();
        fs::remove_dir(p.join("sub")).unwrap();
        fs::remove_dir(p).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn parallel_walk_counts_wide_directory_accurately() {
        let p = fixture();
        let mut expected_bytes = 0u64;
        let mut expected_files = 0u64;
        for i in 0..8 {
            let sub = p.join(format!("pkg-{i}"));
            fs::create_dir(&sub).unwrap();
            let nested = sub.join("nested");
            fs::create_dir(&nested).unwrap();
            let payload = vec![b'a'; (i + 1) * 17];
            fs::write(sub.join("a.txt"), &payload).unwrap();
            fs::write(nested.join("b.txt"), &payload).unwrap();
            expected_bytes += (payload.len() as u64) * 2;
            expected_files += 2;
        }
        let result = collect("wide", p.to_str().unwrap());
        for i in 0..8 {
            let sub = p.join(format!("pkg-{i}"));
            let nested = sub.join("nested");
            fs::remove_file(nested.join("b.txt")).unwrap();
            fs::remove_dir(&nested).unwrap();
            fs::remove_file(sub.join("a.txt")).unwrap();
            fs::remove_dir(&sub).unwrap();
        }
        fs::remove_dir(&p).unwrap();
        assert_eq!(result["status"], "ready");
        assert_eq!(result["partial"], false);
        assert_eq!(result["bytes"], expected_bytes);
        assert_eq!(result["files"], expected_files);
    }
    #[test]
    fn async_worker_preserves_cache_and_updates_on_scan() {
        let p = fixture();
        fs::write(p.join("a.bin"), b"1234").unwrap();
        let mut worker = DiskWorker::new();
        let targets = vec![DirTarget {
            name: "demo".to_string(),
            path: p.to_str().unwrap().to_string(),
        }];
        worker.configure(&targets);

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut snap;
        loop {
            snap = worker.snapshot();
            if snap.len() == 1 && snap[0]["status"] == "ready" && snap[0]["scanning"] == false {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for initial background scan: {snap:?}"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(snap[0]["bytes"], 4);
        assert_eq!(snap[0]["files"], 1);
        assert_eq!(snap[0]["partial"], false);
        let first_ts = snap[0]["scanned_at_ms"].as_u64().unwrap();
        assert!(first_ts > 0);

        // Re-configuring with identical directory preserves ready snapshot without re-scanning.
        fs::write(p.join("b.bin"), b"56789").unwrap();
        worker.configure(&targets);
        let kept = worker.snapshot();
        assert_eq!(kept[0]["status"], "ready");
        assert_eq!(kept[0]["bytes"], 4);
        assert_eq!(kept[0]["scanning"], false);

        // Explicit scan_disk refreshes while keeping prior snapshot until complete.
        let (queued, before) = worker.scan(Some(&["demo".to_string()]));
        assert_eq!(queued, 1);
        assert_eq!(before[0]["status"], "ready");
        assert_eq!(before[0]["bytes"], 4);

        let deadline2 = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            snap = worker.snapshot();
            if snap[0]["bytes"] == 9 && snap[0]["scanning"] == false {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline2,
                "timed out waiting for rescan: {snap:?}"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(snap[0]["status"], "ready");
        assert_eq!(snap[0]["files"], 2);
        assert_eq!(snap[0]["partial"], false);
        assert!(snap[0]["scanned_at_ms"].as_u64().unwrap() >= first_ts);

        worker.shutdown();
        fs::remove_file(p.join("a.bin")).unwrap();
        fs::remove_file(p.join("b.bin")).unwrap();
        fs::remove_dir(&p).unwrap();
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn skips_symlinks_without_following_their_targets() {
        use std::os::unix::fs::symlink;
        let mut root = TreeFixture::new();
        root.write("inside", b"123");
        let mut outside = TreeFixture::new();
        outside.push_dir("nested");
        outside.write("sentinel", b"outside tree");
        let dir_link = root.deepest().join("jump");
        symlink(outside.deepest().parent().unwrap(), &dir_link).unwrap();
        root.files.push(dir_link.clone());
        let file_link = root.deepest().join("file-link");
        symlink(outside.deepest().join("sentinel"), &file_link).unwrap();
        root.files.push(file_link);
        assert!(validate_path("/").is_err());
        assert!(validate_path(dir_link.to_str().unwrap()).is_err());
        assert!(validate_path(dir_link.join("nested").to_str().unwrap()).is_err());

        let result = measure(
            "test",
            root.deepest().to_str().unwrap(),
            100,
            Duration::from_secs(10),
        );
        assert_eq!(result["status"], "ready");
        assert_eq!(result["bytes"], 3);
        assert_eq!(result["files"], 1);
        assert_eq!(result["partial"], false);
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn rejects_nonlocal_or_pseudo_filesystem_roots() {
        assert!(validate_path("/proc").is_err());
        assert!(validate_path("/proc/sys").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn skips_junction_and_rejects_nested_junction_target() {
        // Real NTFS junction: no Developer Mode or symlink privilege required.
        let root = fixture();
        let outside = fixture();
        fs::write(root.join("inside"), b"123").unwrap();
        fs::create_dir(outside.join("nested")).unwrap();
        fs::write(outside.join("nested/sentinel"), b"outside tree").unwrap();
        let link = root.join("jump");
        let ps = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join("System32/WindowsPowerShell/v1.0/powershell.exe");
        let status=std::process::Command::new(ps).args(["-NoProfile","-NonInteractive","-Command",
            "$ErrorActionPreference='Stop'; New-Item -ItemType Junction -Path $env:AHM_TEST_LINK -Target $env:AHM_TEST_TARGET | Out-Null"])
            .env("AHM_TEST_LINK",&link).env("AHM_TEST_TARGET",&outside).status().unwrap();
        assert!(status.success(), "failed to create junction fixture");
        let result = collect("test", root.to_str().unwrap());
        let link_valid = validate_path(link.to_str().unwrap()).is_ok();
        let child_valid = validate_path(link.join("nested").to_str().unwrap()).is_ok();
        fs::remove_dir(&link).unwrap();
        fs::remove_file(root.join("inside")).unwrap();
        fs::remove_dir(root).unwrap();
        fs::remove_file(outside.join("nested/sentinel")).unwrap();
        fs::remove_dir(outside.join("nested")).unwrap();
        fs::remove_dir(outside).unwrap();
        assert_eq!(result["status"], "ready");
        assert_eq!(result["bytes"], 3);
        assert_eq!(result["files"], 1);
        assert_eq!(result["partial"], false);
        assert!(
            !link_valid && !child_valid,
            "junction traversal must be rejected at config validation"
        );
    }
}
