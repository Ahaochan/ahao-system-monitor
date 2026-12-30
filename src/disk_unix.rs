//! Descriptor-relative directory metadata on Linux and macOS. Scanned
//! files are never opened for reading; directory handles pin the objects
//! being inspected even if their path changes during a sample.

use super::{
    now_ms, DiskMeasurement, PathCheckError, CONFIG_ROOT_COMPONENT_BUDGET, SCAN_LEVEL_BUDGET,
};
use std::{
    collections::BTreeSet,
    ffi::{CStr, CString},
    io,
    mem::MaybeUninit,
    os::{
        fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd},
        unix::ffi::OsStrExt,
    },
    path::{Component, Path},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
#[cfg(target_os = "linux")]
use std::{fs::File, io::Read};

#[cfg(target_os = "linux")]
type MountId = u64;
#[cfg(target_os = "macos")]
type MountId = libc::dev_t;

fn refused() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "unsafe or unavailable directory",
    )
}

fn open_at(parent: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
    // No O_CREAT; all handles opened close-on-exec, no link traversal.
    let fd = unsafe {
        libc::openat(
            parent,
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(target_os = "linux")]
fn open_dir(parent: RawFd, name: &CStr) -> io::Result<OwnedFd> {
    // O_PATH permits searching (not reading) ancestors, and does not open a
    // special file/automount for ordinary I/O.
    open_at(parent, name, libc::O_PATH | libc::O_DIRECTORY)
}
#[cfg(target_os = "macos")]
fn open_dir(parent: RawFd, name: &CStr) -> io::Result<OwnedFd> {
    open_at(parent, name, libc::O_RDONLY | libc::O_DIRECTORY)
}

fn stat(fd: RawFd) -> io::Result<libc::stat> {
    let mut s = MaybeUninit::<libc::stat>::uninit();
    if unsafe { libc::fstat(fd, s.as_mut_ptr()) } != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { s.assume_init() })
    }
}

#[cfg(target_os = "linux")]
fn read_bounded(path: &str, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(refused());
    }
    Ok(bytes)
}

#[cfg(target_os = "linux")]
fn mount_id(fd: RawFd) -> io::Result<MountId> {
    // Prefer the mount identity returned by the kernel for the pinned fd.
    // The syscall form avoids a libc symbol-version dependency. Older kernels
    // and seccomp-restricted environments fall back to our own fd metadata.
    let mut s = MaybeUninit::<libc::statx>::zeroed();
    let rc = unsafe {
        libc::syscall(
            libc::SYS_statx,
            fd,
            c"".as_ptr(),
            libc::AT_EMPTY_PATH
                | libc::AT_STATX_DONT_SYNC
                | libc::AT_NO_AUTOMOUNT
                | libc::AT_SYMLINK_NOFOLLOW,
            libc::STATX_MNT_ID,
            s.as_mut_ptr(),
        )
    };
    if rc == 0 {
        let s = unsafe { s.assume_init() };
        if s.stx_mask & libc::STATX_MNT_ID != 0 {
            return Ok(s.stx_mnt_id);
        }
    }
    // Only OS metadata for a descriptor we own, never monitored file contents.
    let info = read_bounded(&format!("/proc/self/fdinfo/{fd}"), 4096)?;
    for line in info.split(|&b| b == b'\n') {
        if let Some(raw) = line.strip_prefix(b"mnt_id:") {
            if let Ok(id) = std::str::from_utf8(raw).unwrap_or("").trim().parse::<u64>() {
                return Ok(id);
            }
        }
    }
    Err(refused())
}

#[cfg(target_os = "linux")]
fn local_fs_type(fs: &[u8]) -> bool {
    // Explicit known local VFS types, not a network-FS denylist. Overlay is
    // accepted for containers; this does not attest to its backing FS.
    matches!(
        fs,
        b"ext2"
            | b"ext3"
            | b"ext4"
            | b"xfs"
            | b"btrfs"
            | b"zfs"
            | b"tmpfs"
            | b"ramfs"
            | b"overlay"
            | b"f2fs"
            | b"ntfs"
            | b"ntfs3"
            | b"vfat"
            | b"msdos"
            | b"exfat"
            | b"iso9660"
            | b"udf"
            | b"squashfs"
            | b"erofs"
            | b"jfs"
            | b"nilfs2"
            | b"reiserfs"
    )
}

#[cfg(target_os = "linux")]
fn require_local(_fd: RawFd, id: MountId) -> io::Result<()> {
    // Read mount metadata only after the fd pins its mount identity. This
    // avoids accepting an ID from an earlier, potentially stale snapshot.
    let info = read_bounded("/proc/self/mountinfo", 4 * 1024 * 1024)?;
    for line in info.split(|&b| b == b'\n') {
        let Some(sep) = line.windows(3).position(|w| w == b" - ") else {
            continue;
        };
        let mut left = line[..sep].split(|&b| b == b' ');
        let observed = left
            .next()
            .and_then(|raw| std::str::from_utf8(raw).ok())
            .and_then(|s| s.parse::<u64>().ok());
        if observed != Some(id) {
            continue;
        }
        if line[sep + 3..]
            .split(|&b| b == b' ')
            .next()
            .is_some_and(local_fs_type)
        {
            return Ok(());
        }
        break;
    }
    Err(refused())
}

#[cfg(target_os = "macos")]
fn mount_id(fd: RawFd) -> io::Result<MountId> {
    Ok(stat(fd)?.st_dev)
}
#[cfg(target_os = "macos")]
fn require_local(fd: RawFd, _id: MountId) -> io::Result<()> {
    let mut s = MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::fstatfs(fd, s.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let s = unsafe { s.assume_init() };
    let fs = unsafe { CStr::from_ptr(s.f_fstypename.as_ptr()) }.to_bytes();
    // MNT_LOCAL alone can be set for manually configured userspace mounts.
    // Accept native local filesystem types only.
    if s.f_flags as u64 & libc::MNT_LOCAL as u64 != 0
        && matches!(
            fs,
            b"apfs" | b"hfs" | b"msdos" | b"exfat" | b"ntfs" | b"udf" | b"cd9660" | b"tmpfs"
        )
    {
        Ok(())
    } else {
        Err(refused())
    }
}

pub(super) struct Root {
    fd: OwnedFd,
    mount: MountId,
}

pub(super) fn checked(path: &str) -> Result<Root, PathCheckError> {
    let p = Path::new(path);
    if path.chars().any(char::is_control)
        || !p.is_absolute()
        || path.starts_with("//")
        || path.split('/').any(|s| s == "." || s == "..")
    {
        return Err(PathCheckError::Unavailable);
    }
    let parts: Vec<_> = p
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect();
    if parts.len() > CONFIG_ROOT_COMPONENT_BUDGET {
        return Err(PathCheckError::TooDeep);
    }
    if parts.is_empty() {
        return Err(PathCheckError::Unavailable);
    }
    let walk = || -> io::Result<Root> {
        let mut fd = open_dir(libc::AT_FDCWD, c"/")?;
        let mut mount = mount_id(fd.as_raw_fd())?;
        require_local(fd.as_raw_fd(), mount)?;
        for (i, part) in parts.iter().enumerate() {
            let name = CString::new(part.as_bytes()).map_err(|_| refused())?;
            let child = open_dir(fd.as_raw_fd(), &name)?;
            let actual = mount_id(child.as_raw_fd())?;
            if actual != mount {
                require_local(child.as_raw_fd(), actual)?;
                // Selecting a project within a local volume is permitted, not
                // the volume's mount root itself.
                if i + 1 == parts.len() {
                    return Err(refused());
                }
            }
            fd = child;
            mount = actual;
        }
        Ok(Root { fd, mount })
    };
    walk().map_err(|_| PathCheckError::Unavailable)
}

fn volume(fd: RawFd) -> Option<(u64, u64)> {
    let mut s = MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::fstatvfs(fd, s.as_mut_ptr()) } != 0 {
        return None;
    }
    let s = unsafe { s.assume_init() };
    let size = if s.f_frsize != 0 {
        s.f_frsize
    } else {
        s.f_bsize
    } as u64;
    if size == 0 {
        return None;
    }
    let total = (s.f_blocks as u64).checked_mul(size)?;
    let avail = (s.f_bavail as u64).checked_mul(size)?;
    (avail <= total).then_some((total, avail))
}

struct Dir(*mut libc::DIR);
impl Dir {
    fn open(anchor: &OwnedFd) -> io::Result<Self> {
        // Open the same directory object via its fd, not its original path.
        let readable = open_at(anchor.as_raw_fd(), c".", libc::O_RDONLY | libc::O_DIRECTORY)?;
        let ptr = unsafe { libc::fdopendir(readable.as_raw_fd()) };
        if ptr.is_null() {
            return Err(io::Error::last_os_error());
        }
        // fdopendir owns readable after success; closedir takes care of it.
        let _ = readable.into_raw_fd();
        Ok(Self(ptr))
    }
    fn fd(&self) -> RawFd {
        unsafe { libc::dirfd(self.0) }
    }
    fn next(&mut self) -> io::Result<Option<CString>> {
        loop {
            #[cfg(target_os = "linux")]
            let errno = unsafe { libc::__errno_location() };
            #[cfg(target_os = "macos")]
            let errno = unsafe { libc::__error() };
            unsafe {
                *errno = 0;
            }
            let entry = unsafe { libc::readdir(self.0) };
            if entry.is_null() {
                let code = unsafe { *errno };
                return if code == 0 {
                    Ok(None)
                } else {
                    Err(io::Error::from_raw_os_error(code))
                };
            }
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            if name == c"." || name == c".." {
                continue;
            }
            return Ok(Some(name.to_owned()));
        }
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        unsafe {
            libc::closedir(self.0);
        }
    }
}

enum Entry {
    Skip,
    MountBoundary,
    File(u64),
    Directory(OwnedFd),
}

#[cfg(target_os = "linux")]
fn inspect(parent: RawFd, name: &CStr, mount: MountId) -> io::Result<Entry> {
    // Open a metadata-only object handle. O_NOFOLLOW pins symlinks themselves;
    // O_PATH never opens FIFOs, devices or ordinary files for reading.
    let fd = open_at(parent, name, libc::O_PATH)?;
    if mount_id(fd.as_raw_fd())? != mount {
        return Ok(Entry::MountBoundary);
    }
    let s = stat(fd.as_raw_fd())?;
    match s.st_mode & libc::S_IFMT {
        libc::S_IFREG => Ok(Entry::File(
            u64::try_from(s.st_size).map_err(|_| refused())?,
        )),
        libc::S_IFDIR => Ok(Entry::Directory(fd)),
        _ => Ok(Entry::Skip),
    }
}

#[cfg(target_os = "macos")]
fn inspect(parent: RawFd, name: &CStr, mount: MountId) -> io::Result<Entry> {
    let mut s = MaybeUninit::<libc::stat>::uninit();
    if unsafe {
        libc::fstatat(
            parent,
            name.as_ptr(),
            s.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    let s = unsafe { s.assume_init() };
    if s.st_dev != mount {
        return Ok(Entry::MountBoundary);
    }
    match s.st_mode & libc::S_IFMT {
        libc::S_IFREG => Ok(Entry::File(
            u64::try_from(s.st_size).map_err(|_| refused())?,
        )),
        libc::S_IFDIR => {
            let fd = open_dir(parent, name)?;
            let actual = stat(fd.as_raw_fd())?;
            if actual.st_dev != mount {
                return Ok(Entry::MountBoundary);
            }
            if actual.st_ino != s.st_ino {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "directory changed during scan",
                ));
            }
            Ok(Entry::Directory(fd))
        }
        _ => Ok(Entry::Skip),
    }
}

pub(super) fn measure(
    path: &str,
    limit: usize,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Option<DiskMeasurement> {
    let start = Instant::now();
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let Ok(root) = checked(path) else {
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
    // fstatvfs on a validated readable directory handle works across OSes;
    // never ask a fresh pathname that could now resolve elsewhere.
    let entries = Dir::open(&root.fd);
    let volume_fd = entries.as_ref().map_or(root.fd.as_raw_fd(), |dir| dir.fd());
    let (volume_total_bytes, volume_available_bytes) = match volume(volume_fd) {
        Some((total, avail)) => (Some(total), Some(avail)),
        None => {
            issues.insert("volume_unavailable");
            (None, None)
        }
    };
    let Ok(entries) = entries else {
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
    let mut stack = vec![entries];
    let (mut bytes, mut files, mut examined) = (0u64, 0u64, 0usize);
    let mut partial = false;
    while let Some(dir) = stack.last_mut() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        if start.elapsed() >= timeout {
            issues.insert("time_limit");
            partial = true;
            break;
        }
        let next = match dir.next() {
            Ok(Some(next)) => next,
            Ok(None) => {
                stack.pop();
                continue;
            }
            Err(_) => {
                issues.insert("entry_unreadable");
                partial = true;
                stack.pop();
                continue;
            }
        };
        if examined == limit {
            issues.insert("entry_limit");
            partial = true;
            break;
        }
        examined += 1;
        match inspect(dir.fd(), &next, root.mount) {
            Ok(Entry::Skip) => {}
            Ok(Entry::MountBoundary) => {
                // Excluded by definition, like directory reparse points.
                issues.insert("mount_boundary");
            }
            Ok(Entry::File(len)) => {
                if let Some(sum) = bytes.checked_add(len) {
                    bytes = sum;
                    files += 1;
                } else {
                    issues.insert("size_overflow");
                    partial = true;
                    break;
                }
            }
            Ok(Entry::Directory(fd)) => {
                if stack.len() >= SCAN_LEVEL_BUDGET {
                    issues.insert("depth_limit");
                    partial = true;
                    continue;
                }
                match Dir::open(&fd) {
                    Ok(dir) => stack.push(dir),
                    Err(_) => {
                        issues.insert("directory_unreadable");
                        partial = true;
                    }
                }
            }
            Err(_) => {
                issues.insert("entry_unreadable");
                partial = true;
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn descriptor_remains_pinned_after_path_replacement() {
        use std::{fs, path::PathBuf};
        let base = super::super::tests::fixture();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_file(self.0.join("original/entry"));
                let _ = fs::remove_file(self.0.join("original/replacement"));
                let _ = fs::remove_file(self.0.join("renamed/entry"));
                let _ = fs::remove_dir(self.0.join("original"));
                let _ = fs::remove_dir(self.0.join("renamed"));
                let _ = fs::remove_dir(&self.0);
            }
        }
        let _cleanup = Cleanup(base.clone());
        let original = base.join("original");
        fs::create_dir(&original).unwrap();
        fs::write(original.join("entry"), b"123").unwrap();
        let root = checked(original.to_str().unwrap()).unwrap();

        fs::rename(&original, base.join("renamed")).unwrap();
        fs::create_dir(&original).unwrap();
        fs::write(original.join("replacement"), b"45678").unwrap();

        let mut dir = Dir::open(&root.fd).unwrap();
        assert_eq!(dir.next().unwrap().unwrap().as_c_str(), c"entry");
        assert!(matches!(
            inspect(dir.fd(), c"entry", root.mount).unwrap(),
            Entry::File(3)
        ));
        assert!(dir.next().unwrap().is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn network_and_unknown_fs_types_are_not_local() {
        for name in [
            b"nfs".as_slice(),
            b"nfs4",
            b"cifs",
            b"smb3",
            b"9p",
            b"fuse.sshfs",
            b"fuseblk",
            b"autofs",
            b"proc",
            b"unknown",
        ] {
            assert!(!local_fs_type(name));
        }
        for name in [b"ext4".as_slice(), b"btrfs", b"xfs", b"tmpfs", b"overlay"] {
            assert!(local_fs_type(name));
        }
    }
}
