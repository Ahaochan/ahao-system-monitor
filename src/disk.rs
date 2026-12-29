//! Bounded, read-only directory sizing. Counts logical file lengths per directory entry,
//! not unique physical allocation. No file contents are read.
#[cfg(any(windows, test))]
use serde_json::json;
use serde_json::Value;
use std::time::Duration;
#[cfg(windows)]
use std::{collections::BTreeSet, io, time::Instant};
#[cfg(any(windows, test))]
use std::{
    fs,
    path::{Component, Path, PathBuf},
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "disk_unix.rs"]
mod unix;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use unix::{checked, measure};

const ENTRY_BUDGET: usize = 20_000;
const TIME_BUDGET: Duration = Duration::from_millis(250);
/// Bound the number of ancestor handles held for a configured absolute path.
const CONFIG_ROOT_COMPONENT_BUDGET: usize = 64;
/// Bound the traversal stack independently; the selected directory is level one.
const SCAN_LEVEL_BUDGET: usize = 64;
const INVALID_PATH: &str =
    "invalid directory name or path; supply an absolute local project directory";

#[derive(Debug, Clone, Copy)]
enum PathCheckError {
    Unavailable,
    TooDeep,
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

pub fn collect(name: &str, path: &str) -> Value {
    measure(name, path, ENTRY_BUDGET, TIME_BUDGET)
}
#[cfg(windows)]
fn measure(name: &str, path: &str, limit: usize, timeout: Duration) -> Value {
    let start = Instant::now();
    let mut out = json!({"name":name,"path":path,"bytes":null,"files":null,"partial":true,
                         "volume_total_bytes":null,"volume_available_bytes":null,"issues":[]});
    let Ok((root, _ancestors)) = checked(path) else {
        out["issues"] = json!(["directory_unavailable"]);
        return out;
    };
    let mut issues = BTreeSet::new();
    if let Some((total, avail)) = platform::volume(&root) {
        out["volume_total_bytes"] = json!(total);
        out["volume_available_bytes"] = json!(avail);
    } else {
        issues.insert("volume_unavailable");
    }
    let Ok(entries) = fs::read_dir(&root) else {
        issues.insert("directory_unreadable");
        out["issues"] = json!(issues);
        return out;
    };
    let mut stack = vec![Frame {
        _guard: None,
        entries,
    }];
    let (mut bytes, mut files, mut examined) = (0u64, 0u64, 0usize);
    let mut partial = false;
    while !stack.is_empty() {
        if start.elapsed() >= timeout {
            issues.insert("time_limit");
            partial = true;
            break;
        }
        let Some(next) = stack.last_mut().unwrap().entries.next() else {
            stack.pop();
            continue;
        };
        if examined == limit {
            issues.insert("entry_limit");
            partial = true;
            break;
        }
        examined += 1;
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
        // DirEntry::metadata never follows a symbolic link. Exclude *all* reparse
        // points, including junctions, cloud placeholders and directory mount points.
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
                break;
            }
        } else if meta.is_dir() {
            if stack.len() >= SCAN_LEVEL_BUDGET {
                issues.insert("depth_limit");
                partial = true;
                continue;
            }
            if !entry.file_name().to_str().is_some_and(platform::safe_part) {
                issues.insert("unsafe_name");
                partial = true;
                continue;
            }
            let sub = entry.path();
            // Recheck the opened object rather than trusting earlier enumeration.
            match platform::guard(&sub).and_then(|g| fs::read_dir(&sub).map(|r| (g, r))) {
                Ok((guard, entries)) => stack.push(Frame {
                    _guard: Some(guard),
                    entries,
                }),
                Err(_) => {
                    issues.insert("directory_unreadable");
                    partial = true;
                }
            }
        }
    }
    out["bytes"] = json!(bytes);
    out["files"] = json!(files);
    out["partial"] = json!(partial);
    out["issues"] = json!(issues);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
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
        assert_eq!(empty["bytes"], 0);
        assert_eq!(empty["files"], 0);
        assert_eq!(empty["partial"], false);
        fs::create_dir(p.join("sub")).unwrap();
        fs::write(p.join("one"), b"123").unwrap();
        fs::write(p.join("sub").join("two"), b"12345").unwrap();
        let o = collect("test", s);
        assert_eq!(o["bytes"], 8);
        assert_eq!(o["files"], 2);
        assert_eq!(o["partial"], false);
        assert!(
            o["volume_total_bytes"].as_u64().unwrap() > 0
                && o["volume_available_bytes"].as_u64().is_some()
        );
        let b = measure("test", s, 1, Duration::from_secs(2));
        assert_eq!(b["partial"], true);
        assert!(b["issues"]
            .as_array()
            .unwrap()
            .contains(&json!("entry_limit")));
        let t = measure("test", s, 100, Duration::ZERO);
        assert_eq!(t["partial"], true);
        assert_eq!(
            t["issues"]
                .as_array()
                .unwrap()
                .contains(&json!("time_limit")),
            true
        );
        let missing = collect("test", p.join("missing").to_str().unwrap());
        assert!(missing["bytes"].is_null());
        assert!(missing["files"].is_null());
        assert_eq!(missing["partial"], true);
        // Only remove the exact synthetic files and directories created by this test.
        fs::remove_file(p.join("one")).unwrap();
        fs::remove_file(p.join("sub/two")).unwrap();
        fs::remove_dir(p.join("sub")).unwrap();
        fs::remove_dir(p).unwrap();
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
        assert_eq!(result["bytes"], 3);
        assert_eq!(result["files"], 1);
        assert_eq!(result["partial"], false);
        assert!(
            !link_valid && !child_valid,
            "junction traversal must be rejected at config validation"
        );
    }
}
